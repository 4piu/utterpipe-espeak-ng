//! Protocol major 2 (`UtterPipe` SPEC-V2) over the real executable.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

const CONTROL: u8 = 0x01;
const DATA: u8 = 0x02;
const END: u8 = 0b01;
const ABORT: u8 = 0b10;
const WAV: &str = "audio/wav;codec=pcm_s16le";
const LONG_TEXT: &str = "This sentence is long on purpose, so that its audio is larger than \
    the smallest stream window and the provider has to wait for credit before it sends the rest.";

#[derive(Debug)]
enum Seen {
    Control(Value),
    Data {
        stream: u32,
        flags: u8,
        bytes: Vec<u8>,
    },
}

struct Provider {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    _temp: TempDir,
    temp_path: std::path::PathBuf,
}

impl Provider {
    /// Spawns the provider and completes a hello that selects major 2.
    fn hello(session: &str, extensions: &Value) -> (Self, Value) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_utterpipe-espeak-ng"))
            .args(["protocol", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let temp = TempDir::new().unwrap();
        let mut provider = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: child.stdout.take().unwrap(),
            child,
            temp_path: temp.path().to_owned(),
            _temp: temp,
        };
        let hello = json!({"kind":"request","id":"hello","method":"protocol.hello","params":{
            "protocol":"utterpipe.tts","versions":[2,1],"expected_provider":"espeak-ng",
            "session":session,"utterance_schema_profiles":["utterpipe.utterance-options/1"],
            "host":{"name":"integration-test","version":"0.1.0"},"extensions":extensions
        }});
        // The hello exchange is UTP1 in every major.
        let payload = serde_json::to_vec(&hello).unwrap();
        let mut header = [0_u8; 12];
        header[..4].copy_from_slice(b"UTP1");
        header[4] = CONTROL;
        header[8..].copy_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        provider.stdin.write_all(&header).unwrap();
        provider.stdin.write_all(&payload).unwrap();
        provider.stdin.flush().unwrap();
        let mut header = [0_u8; 12];
        provider.stdout.read_exact(&mut header).unwrap();
        assert_eq!(&header[..4], b"UTP1");
        let mut payload = vec![0_u8; u32::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        provider.stdout.read_exact(&mut payload).unwrap();
        (provider, serde_json::from_slice(&payload).unwrap())
    }

    fn runtime(slots: u32, window: u32) -> (Self, Value) {
        let (mut provider, hello) = Self::hello("runtime", &json!([]));
        assert_eq!(hello["result"]["framing"], "UTP2", "{hello}");
        let init = provider.initialize(&json!({"synthesis": slots}), window);
        (provider, init)
    }

    fn initialize(&mut self, slots: &Value, window: u32) -> Value {
        let params = json!({
            "data_dir": self.temp_path.join("data"),
            "cache_dir": self.temp_path.join("cache"),
            "provider_options": {},
            "limits": {"max_text_code_points": 4096, "max_audio_bytes": 4_194_304,
                       "synthesis_timeout_ms": 10_000},
            "accepted_audio_deliveries": [{"mode":"complete","format":WAV}],
            "slots": slots,
            "initial_stream_window_bytes": window
        });
        self.request("init", "session.initialize", params);
        self.control()
    }

    fn send(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut header = [0_u8; 16];
        header[..4].copy_from_slice(b"UTP2");
        header[4] = kind;
        header[5] = flags;
        header[8..12].copy_from_slice(&stream.to_be_bytes());
        header[12..].copy_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        self.stdin.write_all(&header).unwrap();
        self.stdin.write_all(payload).unwrap();
        self.stdin.flush().unwrap();
    }

    #[allow(clippy::needless_pass_by_value)]
    fn request(&mut self, id: &str, method: &str, params: Value) {
        let message = json!({"kind":"request","id":id,"method":method,"params":params});
        self.send(CONTROL, 0, 0, &serde_json::to_vec(&message).unwrap());
    }

    fn start(&mut self, id: &str, text: &str) {
        self.request(
            id,
            "synthesis.start",
            json!({"text":text,"audio_delivery":{"mode":"complete","format":WAV}}),
        );
    }

    fn credit(&mut self, stream: u32, bytes: u32) {
        let event = json!({"kind":"event","event":"stream.credit","params":{"stream":stream,"bytes":bytes}});
        self.send(CONTROL, 0, 0, &serde_json::to_vec(&event).unwrap());
    }

    fn next(&mut self) -> Seen {
        let mut header = [0_u8; 16];
        self.stdout.read_exact(&mut header).unwrap();
        assert_eq!(&header[..4], b"UTP2");
        assert_eq!(&header[6..8], &[0, 0]);
        let stream = u32::from_be_bytes(header[8..12].try_into().unwrap());
        let length = u32::from_be_bytes(header[12..].try_into().unwrap()) as usize;
        assert!(length <= 1_048_576);
        let mut payload = vec![0_u8; length];
        self.stdout.read_exact(&mut payload).unwrap();
        match header[4] {
            CONTROL => {
                assert_eq!((stream, header[5]), (0, 0));
                Seen::Control(serde_json::from_slice(&payload).unwrap())
            }
            DATA => Seen::Data {
                stream,
                flags: header[5],
                bytes: payload,
            },
            kind => panic!("unknown frame kind {kind}"),
        }
    }

    fn control(&mut self) -> Value {
        match self.next() {
            Seen::Control(message) => message,
            data @ Seen::Data { .. } => panic!("expected a control frame, got {data:?}"),
        }
    }

    fn shutdown(mut self) {
        self.request("shutdown", "session.shutdown", json!({}));
        assert_eq!(self.control()["result"]["accepted"], true);
        // The provider exits on its own, with stdin still open (v1 §16).
        assert!(self.child.wait().unwrap().success());
    }
}

#[test]
fn hello_offers_v2_with_slots_and_rejects_required_extensions() {
    let (provider, hello) = Provider::hello("inspect", &json!([]));
    let result = &hello["result"];
    assert_eq!(result["version"], 2);
    assert_eq!(result["framing"], "UTP2");
    assert_eq!(result["extensions"], json!([]));
    assert_eq!(result["max_slots"], json!({"synthesis":4,"management":1}));
    provider.shutdown();

    let (provider, hello) = Provider::hello(
        "inspect",
        &json!([{"name":"utterpipe.upload","versions":[1],"required":true}]),
    );
    assert_eq!(hello["error"]["code"], "unsupported_extension");
    drop(provider);
}

#[test]
fn initialization_grants_up_to_four_synthesis_slots() {
    let (provider, init) = Provider::runtime(8, 65_536);
    assert_eq!(init["result"]["slots"], json!({"synthesis":4}));
    provider.shutdown();

    let (mut provider, _) = Provider::hello("runtime", &json!([]));
    let init = provider.initialize(&json!({"management":1}), 65_536);
    assert_eq!(init["error"]["code"], "invalid_message");
    let init = provider.initialize(&json!({}), 1_024);
    assert_eq!(init["error"]["code"], "invalid_message");
    provider.shutdown();
}

#[test]
fn concurrent_syntheses_each_get_their_own_complete_stream() {
    let (mut provider, _) = Provider::runtime(4, 262_144);
    for id in ["a", "b", "c", "d"] {
        provider.start(id, "Four at once.");
    }
    let mut streams = BTreeMap::new();
    let mut audio: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut ended = Vec::new();
    let mut results = BTreeMap::new();
    while results.len() < 4 {
        match provider.next() {
            Seen::Control(message) if message["event"] == "stream.open" => {
                let params = &message["params"];
                assert_eq!(params["content"]["type"], "audio");
                assert_eq!(params["content"]["format"], WAV);
                let stream = u32::try_from(params["stream"].as_u64().unwrap()).unwrap();
                streams.insert(params["request_id"].as_str().unwrap().to_owned(), stream);
                audio.insert(stream, Vec::new());
            }
            Seen::Data {
                stream,
                flags,
                bytes,
            } => {
                audio.get_mut(&stream).unwrap().extend(bytes);
                if flags == END {
                    ended.push(stream);
                }
            }
            Seen::Control(message) => {
                let stream =
                    u32::try_from(message["result"]["audio"]["stream"].as_u64().unwrap()).unwrap();
                assert!(ended.contains(&stream), "the result follows END");
                results.insert(message["id"].as_str().unwrap().to_owned(), stream);
            }
        }
    }
    assert_eq!(streams, results);
    let mut numbers: Vec<u32> = streams.values().copied().collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [1, 3, 5, 7]);
    // Same text, same voice: every worker produced the same WAV.
    let first = &audio[&1];
    assert_eq!(&first[..4], b"RIFF");
    assert!(audio.values().all(|bytes| bytes == first));
    provider.shutdown();
}

#[test]
fn credit_holds_the_slot_busy_until_cancel_aborts_the_stream() {
    let (mut provider, init) = Provider::runtime(1, 65_536);
    assert_eq!(init["result"]["slots"], json!({"synthesis":1}));
    provider.start("long", LONG_TEXT);
    let open = provider.control();
    assert_eq!(open["event"], "stream.open");
    let total = open["params"]["content"]["byte_length"].as_u64().unwrap();
    assert!(total > 65_536, "the text yields more than one window");

    // Exactly one window arrives, without END.
    let mut received = 0;
    while received < 65_536 {
        match provider.next() {
            Seen::Data {
                stream: 1,
                flags: 0,
                bytes,
            } => received += bytes.len(),
            other => panic!("expected data on stream 1, got {other:?}"),
        }
    }
    assert_eq!(received, 65_536);

    // Its audio still waits for credit, so it holds the only slot; nothing
    // else is sent before this answer.
    provider.start("second", "Too many.");
    assert_eq!(provider.control()["error"]["code"], "busy");

    // ABORT, then the cancel response, then cancelled.
    provider.request("cancel", "synthesis.cancel", json!({"request_id":"long"}));
    match provider.next() {
        Seen::Data {
            stream: 1,
            flags: ABORT,
            bytes,
        } => assert_eq!(bytes, Vec::<u8>::new()),
        other => panic!("expected ABORT, got {other:?}"),
    }
    let cancel = provider.control();
    assert_eq!(
        (cancel["id"].as_str(), &cancel["result"]["accepted"]),
        (Some("cancel"), &json!(true))
    );
    let ended = provider.control();
    assert_eq!(
        (ended["id"].as_str(), &ended["error"]["code"]),
        (Some("long"), &json!("cancelled"))
    );

    // A late grant for the aborted stream is ignored; the slot is free.
    provider.credit(1, 65_536);
    provider.start("third", "Now it fits.");
    assert_eq!(provider.control()["params"]["stream"], 3);
    let mut done = false;
    while !done {
        if let Seen::Control(message) = provider.next() {
            assert_eq!(message["result"]["audio"]["stream"], 3, "{message}");
            done = true;
        }
    }
    provider.shutdown();
}

#[test]
fn credit_lets_a_stalled_stream_finish() {
    let (mut provider, _) = Provider::runtime(1, 65_536);
    provider.start("long", LONG_TEXT);
    let open = provider.control();
    let total =
        usize::try_from(open["params"]["content"]["byte_length"].as_u64().unwrap()).unwrap();
    let mut received = 0;
    while received < 65_536 {
        if let Seen::Data { bytes, .. } = provider.next() {
            received += bytes.len();
        }
    }
    provider.credit(1, 16_777_216);
    loop {
        match provider.next() {
            Seen::Data { bytes, flags, .. } => {
                received += bytes.len();
                assert!(flags == 0 || flags == END);
            }
            Seen::Control(message) => {
                assert_eq!(message["result"], json!({"audio":{"stream":1}}));
                break;
            }
        }
    }
    assert_eq!(received, total);
    provider.shutdown();
}

#[test]
fn shutdown_cancels_audio_waiting_for_credit() {
    let (mut provider, _) = Provider::runtime(1, 65_536);
    provider.start("long", LONG_TEXT);
    assert_eq!(provider.control()["event"], "stream.open");
    let mut received = 0;
    while received < 65_536 {
        if let Seen::Data { bytes, .. } = provider.next() {
            received += bytes.len();
        }
    }
    provider.request("shutdown", "session.shutdown", json!({}));
    match provider.next() {
        Seen::Data {
            stream: 1,
            flags: ABORT,
            ..
        } => {}
        other => panic!("expected ABORT, got {other:?}"),
    }
    assert_eq!(provider.control()["error"]["code"], "cancelled");
    assert_eq!(provider.control()["result"]["accepted"], true);
    assert!(provider.child.wait().unwrap().success());
}
