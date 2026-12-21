//! Measurements for a `watch` command (issue #111): how many picture tokens, how much latency
//! and how much understanding several pictures of a moving screen bring, against one picture.
//!
//! The frames come from `page.html`, captured by `capture.sh` as the app captures the screen.
//! Each trial opens a fresh realtime session in text mode with the app's instructions, sends
//! the pictures of one condition, oldest first, then one question, and records the reply,
//! the time to its first word and to its end, and the tokens `response.done` reports.
//!
//! It spends tokens, so it runs on demand only, never in CI:
//!
//! ```text
//! OPENAI_API_KEY=... cargo run -q -p osd-engine --example watch_measure -- FRAMES_DIR [RUNS]
//! ```
//!
//! One JSON line per trial goes to standard output.

// The report on standard output is what this tool is for.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use osd_engine::cost;
use osd_engine::protocol::{ServerEvent, SessionSettings, parse_server_event, session_update};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

const MODEL: &str = "gpt-realtime-2.1";
/// Longest one trial may take.
const TRIAL_TIME: Duration = Duration::from_secs(90);

/// A scene of `page.html` and what to ask about it.
struct Scene {
    name: &'static str,
    question: &'static str,
}

const SCENES: [Scene; 3] = [
    Scene {
        name: "counter",
        question: "A number on the screen changes. List every value you can see, in order, then say how it changes.",
    },
    Scene { name: "ball", question: "Describe how the red ball moved, step by step, and where it is now." },
    Scene {
        name: "street",
        question: "Describe what happened on the street, in order: the traffic light, the car and anyone else.",
    },
];

/// Which frames a trial sends, by second (frame `i` is taken at `i` s, 0 to 10).
struct Condition {
    name: &'static str,
    frames: &'static [usize],
    /// Every picture but the last is small, at low detail.
    small_before_last: bool,
    /// Frames that look the same as the last one kept are left out, as a local check would.
    drop_unchanged: bool,
}

const CONDITIONS: [Condition; 6] = [
    Condition {
        name: "one picture at the end",
        frames: &[10],
        small_before_last: false,
        drop_unchanged: false,
    },
    Condition {
        name: "4 frames over 10 s",
        frames: &[1, 4, 7, 10],
        small_before_last: false,
        drop_unchanged: false,
    },
    Condition {
        name: "4 frames over 10 s, small before the last",
        frames: &[1, 4, 7, 10],
        small_before_last: true,
        drop_unchanged: false,
    },
    Condition {
        name: "6 frames, every 2 s",
        frames: &[0, 2, 4, 6, 8, 10],
        small_before_last: false,
        drop_unchanged: false,
    },
    Condition {
        name: "11 frames, every 1 s",
        frames: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        small_before_last: false,
        drop_unchanged: false,
    },
    Condition {
        name: "11 frames, every 1 s, unchanged dropped",
        frames: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        small_before_last: false,
        drop_unchanged: true,
    },
];

/// One picture to send.
struct Picture {
    second: usize,
    jpeg: Vec<u8>,
    is_small: bool,
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The pictures of `condition` for `scene`, and how many were dropped as unchanged.
fn pictures(dir: &Path, scene: &Scene, condition: &Condition) -> (Vec<Picture>, usize) {
    let full = |second: usize| dir.join(scene.name).join(format!("full_{second:02}.jpg"));
    let small = |second: usize| dir.join(scene.name).join(format!("small_{second:02}.jpg"));
    let signature = |second: usize| dir.join(scene.name).join(format!("sig_{second:02}.png"));
    let mut kept: Vec<usize> = Vec::new();
    let mut dropped = 0;
    let mut last_small: Option<Vec<u8>> = None;
    for &second in condition.frames {
        let this = read(&signature(second));
        if condition.drop_unchanged && last_small.as_ref() == Some(&this) {
            dropped += 1;
            continue;
        }
        last_small = Some(this);
        kept.push(second);
    }
    let count = kept.len();
    let pictures = kept
        .into_iter()
        .enumerate()
        .map(|(index, second)| {
            let is_small = condition.small_before_last && index + 1 < count;
            let jpeg = if is_small { read(&small(second)) } else { read(&full(second)) };
            Picture { second, jpeg, is_small }
        })
        .collect();
    (pictures, dropped)
}

fn picture_item(index: usize, count: usize, picture: &Picture) -> Value {
    let url = format!("data:image/jpeg;base64,{}", STANDARD.encode(&picture.jpeg));
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": format!("Picture {} of {count}, taken at +{} s:", index + 1, picture.second) },
                { "type": "input_image", "image_url": url, "detail": if picture.is_small { "low" } else { "high" } },
            ],
        },
    })
}

/// What one trial measured.
#[derive(Default)]
struct Measure {
    first_word: Option<Duration>,
    done: Option<Duration>,
    reply: String,
    usage: Option<osd_engine::protocol::Usage>,
}

async fn trial(key: &str, pictures: &[Picture], question: &str) -> Result<Measure, String> {
    let mut request = format!("wss://api.openai.com/v1/realtime?model={MODEL}")
        .into_client_request()
        .map_err(|error| error.to_string())?;
    let mut bearer =
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| "unusable key".to_owned())?;
    bearer.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, bearer);
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (socket, _) = tokio_tungstenite::connect_async(request).await.map_err(|error| error.to_string())?;
    let (mut writer, mut reader) = socket.split();
    let settings = SessionSettings {
        instructions: osd_engine::instructions::build(1280, 720, false),
        voice: "marin".to_owned(),
        is_text_only: true,
        tools: Vec::new(),
    };
    let mut outgoing = vec![session_update(&settings)];
    let count = pictures.len();
    outgoing.extend(pictures.iter().enumerate().map(|(index, picture)| picture_item(index, count, picture)));
    let note = if count == 1 {
        "This picture of the screen was taken just now, after 10 seconds in which the screen kept changing."
            .to_owned()
    } else {
        format!("These {count} pictures of the screen were taken over the last 10 seconds, oldest first.")
    };
    outgoing.push(json!({
        "type": "conversation.item.create",
        "item": { "type": "message", "role": "user", "content": [
            { "type": "input_text", "text": format!("{note} {question} Answer in at most three short sentences.") },
        ] },
    }));
    let mut started = None;
    let mut measure = Measure::default();
    let deadline = Instant::now() + TRIAL_TIME;
    let mut is_updated = false;
    while Instant::now() < deadline {
        let Ok(next) = tokio::time::timeout(Duration::from_secs(30), reader.next()).await else {
            return Err("the service went quiet".to_owned());
        };
        let Some(Ok(Message::Text(text))) = next else {
            return Err("the connection closed".to_owned());
        };
        let event: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
        match event["type"].as_str().unwrap_or_default() {
            "session.created" => {
                for message in outgoing.drain(..1) {
                    writer
                        .send(Message::Text(message.to_string().into()))
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            "session.updated" if !is_updated => {
                is_updated = true;
                for message in outgoing.drain(..) {
                    writer
                        .send(Message::Text(message.to_string().into()))
                        .await
                        .map_err(|error| error.to_string())?;
                }
                let create = json!({ "type": "response.create", "response": {
                    "output_modalities": ["text"], "tool_choice": "none" } });
                writer
                    .send(Message::Text(create.to_string().into()))
                    .await
                    .map_err(|error| error.to_string())?;
                started = Some(Instant::now());
            }
            "response.output_text.delta" => {
                if measure.first_word.is_none() {
                    measure.first_word = started.map(|at| at.elapsed());
                }
                measure.reply.push_str(event["delta"].as_str().unwrap_or_default());
            }
            "response.done" => {
                measure.done = started.map(|at| at.elapsed());
                if let Some(ServerEvent::ResponseDone { usage, .. }) = parse_server_event(text.as_str()) {
                    measure.usage = usage;
                }
                let _ = writer.close().await;
                return Ok(measure);
            }
            "error" => return Err(event["error"]["message"].as_str().unwrap_or("error").to_owned()),
            _ => {}
        }
    }
    Err("the trial ran out of time".to_owned())
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("the folder of captured frames"));
    let runs: usize = args.next().and_then(|text| text.parse().ok()).unwrap_or(1);
    let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    let mut total = 0.0;
    for run in 1..=runs {
        for scene in &SCENES {
            for condition in &CONDITIONS {
                let (pictures, dropped) = pictures(&dir, scene, condition);
                let result = trial(&key, &pictures, scene.question).await;
                let line = match result {
                    Ok(measure) => {
                        let usage = measure.usage.unwrap_or_default();
                        let dollars = cost::price(MODEL, &cost::Usage::Reply(usage)).unwrap_or(0.0);
                        total += dollars;
                        json!({
                            "run": run, "scene": scene.name, "condition": condition.name,
                            "pictures": pictures.len(), "dropped": dropped,
                            "image_tokens": usage.details.image_in, "text_tokens_in": usage.details.text_in,
                            "input_tokens": usage.input, "output_tokens": usage.output,
                            "first_word_ms": measure.first_word.map(|at| at.as_millis()),
                            "done_ms": measure.done.map(|at| at.as_millis()),
                            "dollars": dollars, "reply": measure.reply,
                        })
                    }
                    Err(error) => {
                        json!({ "run": run, "scene": scene.name, "condition": condition.name, "error": error })
                    }
                };
                println!("{line}");
            }
        }
    }
    eprintln!("total ${total:.4}");
}
