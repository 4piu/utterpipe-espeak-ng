//! Protocol major 2 (`UtterPipe` SPEC-V2): UTP2 framing, credit-controlled
//! audio streams, and several syntheses at once.
//!
//! libespeak-ng keeps its state in process globals, so each synthesis already
//! runs in its own `engine-worker` process; v2 lets up to
//! [`MAX_SYNTHESIS_SLOTS`] of them run side by side. This loop is the only
//! writer, which keeps the ordering rules: `stream.open` before data, `END`
//! before the terminal response, and on cancel `ABORT`, the cancel response,
//! then `cancelled`.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    CANCELLATION_GRACE, CancelParams, InitializedState, MAX_SAFE_JSON_INTEGER, ProtocolFailure,
    SessionMode, SynthesisJob, WireError, catalog_items, decode_params, initialize_management,
    initialize_runtime, is_management_method, is_runtime_method, map_synthesis_error,
    require_empty_params, utterance_options_schema, utterance_schema_digest,
};
use crate::{
    WAV_FORMAT,
    engine::{EngineError, SynthesizedAudio},
    wire::{Request, decode_strict_json},
};

/// Worker processes are about 10–18 MB and finish a sentence in milliseconds.
pub const MAX_SYNTHESIS_SLOTS: u32 = 4;
/// Management calls answer at once, so they never overlap.
pub const MAX_MANAGEMENT_SLOTS: u32 = 1;

const MAGIC: &[u8; 4] = b"UTP2";
const HEADER_LENGTH: usize = 16;
const CONTROL: u8 = 0x01;
const DATA: u8 = 0x02;
const END: u8 = 0b01;
const ABORT: u8 = 0b10;
const MAX_CONTROL_BYTES: usize = 1_048_576;
const MAX_DATA_BYTES: usize = 1_048_576;
const DEFAULT_WINDOW: u64 = 262_144;
const MIN_WINDOW: u64 = 65_536;
const MAX_WINDOW: u64 = 16_777_216;
const MAX_GRANT: u64 = 16_777_216;

/// A validated frame. Host data frames are fatal in the core, so only the
/// kind and payload matter here.
struct Frame {
    kind: u8,
    payload: Vec<u8>,
}

/// One UTP2 frame, validated as SPEC-V2 §4.2 requires; `None` at clean EOF.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Frame>, ()> {
    let mut header = [0_u8; HEADER_LENGTH];
    match reader.read(&mut header[..1]).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(_) => return Err(()),
    }
    reader.read_exact(&mut header[1..]).await.map_err(|_| ())?;
    let kind = header[4];
    let flags = header[5];
    let stream = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let length = u32::from_be_bytes([header[12], header[13], header[14], header[15]]) as usize;
    let valid = &header[..4] == MAGIC
        && header[6..8] == [0, 0]
        && flags & !(END | ABORT) == 0
        && flags != END | ABORT
        && match kind {
            CONTROL => stream == 0 && flags == 0 && (2..=MAX_CONTROL_BYTES).contains(&length),
            DATA => stream != 0 && length <= MAX_DATA_BYTES && (flags != ABORT || length == 0),
            _ => false,
        };
    if !valid {
        return Err(());
    }
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload).await.map_err(|_| ())?;
    Ok(Some(Frame { kind, payload }))
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: u8,
    flags: u8,
    stream: u32,
    payload: &[u8],
) -> Result<(), ProtocolFailure> {
    let length = u32::try_from(payload.len()).map_err(|_| ProtocolFailure::Output)?;
    let mut header = [0_u8; HEADER_LENGTH];
    header[..4].copy_from_slice(MAGIC);
    header[4] = kind;
    header[5] = flags;
    header[8..12].copy_from_slice(&stream.to_be_bytes());
    header[12..].copy_from_slice(&length.to_be_bytes());
    let output = async {
        writer.write_all(&header).await?;
        writer.write_all(payload).await?;
        writer.flush().await
    };
    output.await.map_err(|_| ProtocolFailure::Output)
}

async fn write_control<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Value,
) -> Result<(), ProtocolFailure> {
    let payload = serde_json::to_vec(message).map_err(|_| ProtocolFailure::Output)?;
    write_frame(writer, CONTROL, 0, 0, &payload).await
}

async fn write_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: &str,
    result: Value,
) -> Result<(), ProtocolFailure> {
    write_control(writer, &json!({"kind":"response","id":id,"result":result})).await
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: &str,
    error: &WireError,
) -> Result<(), ProtocolFailure> {
    write_control(
        writer,
        &json!({"kind":"response","id":id,"error":{"code":error.code,"message":error.message}}),
    )
    .await
}

/// Major 2's additions to the hello result (SPEC-V2 §4.1, §7, §8.1). No
/// extensions are implemented, so a required offer cannot be met.
pub(super) fn hello_v2(
    offers: &[super::ExtensionOffer],
    result: &mut Value,
) -> Result<(), WireError> {
    if offers
        .iter()
        .any(|offer| offer.name.is_empty() || offer.versions.is_empty())
    {
        return Err(WireError::new(
            "invalid_message",
            "extension offers need a name and versions",
        ));
    }
    if offers.iter().any(|offer| offer.required) {
        return Err(WireError::new(
            "unsupported_extension",
            "this provider implements no protocol extensions",
        ));
    }
    result["version"] = json!(2);
    result["framing"] = json!("UTP2");
    result["extensions"] = json!([]);
    result["required_extensions"] = json!([]);
    result["max_slots"] = json!({
        "synthesis": MAX_SYNTHESIS_SLOTS,
        "management": MAX_MANAGEMENT_SLOTS
    });
    Ok(())
}

fn cancelled() -> WireError {
    WireError::new("cancelled", "synthesis was cancelled")
}

/// Audio on its way to the host, paced by credit.
struct Outgoing {
    stream: u32,
    bytes: Vec<u8>,
    sent: usize,
    credit: u64,
}

struct Active {
    cancellation: CancellationToken,
    cancelled: bool,
    /// The worker, until its outcome arrives.
    task: Option<JoinHandle<()>>,
    audio: Option<Outgoing>,
}

struct Session {
    mode: SessionMode,
    state: Option<InitializedState>,
    synthesis_slots: u32,
    window: u64,
    next_stream: u32,
    active: BTreeMap<String, Active>,
}

type Outcome = (String, Result<SynthesizedAudio, EngineError>);

/// Serves the rest of a session after a hello that selected major 2.
pub async fn run<R, W>(reader: R, mut writer: W, mode: SessionMode) -> Result<(), ProtocolFailure>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    // A reader task, so a finishing synthesis never interrupts a half-read
    // frame.
    let (input_tx, mut input) = mpsc::channel(16);
    let reader_task = tokio::spawn(async move {
        let mut reader = reader;
        loop {
            let frame = read_frame(&mut reader).await;
            let done = !matches!(frame, Ok(Some(_)));
            if let Some(frame) = frame.transpose()
                && input_tx.send(frame).await.is_err()
            {
                break;
            }
            if done {
                break;
            }
        }
    });
    let (outcome_tx, mut outcomes) = mpsc::channel::<Outcome>(MAX_SYNTHESIS_SLOTS as usize);
    let mut session = Session {
        mode,
        state: None,
        synthesis_slots: 0,
        window: DEFAULT_WINDOW,
        next_stream: 1,
        active: BTreeMap::new(),
    };
    let result = loop {
        tokio::select! {
            Some((id, outcome)) = outcomes.recv() => {
                if let Err(error) = session.finished(&id, outcome, &mut writer).await {
                    break Err(error);
                }
            }
            frame = input.recv() => match frame {
                None => break Ok(()),
                Some(Err(())) => break Err(ProtocolFailure::Input),
                Some(Ok(frame)) => match session.handle(frame, &mut writer, &outcome_tx).await {
                    Ok(true) => break Ok(()),
                    Ok(false) => {}
                    Err(error) => break Err(error),
                },
            },
        }
    };
    reader_task.abort();
    let stopped = session.stop_all().await;
    result.and(stopped)
}

impl Session {
    /// One frame from the host. `Ok(true)` ends the session.
    async fn handle<W: AsyncWrite + Unpin>(
        &mut self,
        frame: Frame,
        writer: &mut W,
        outcomes: &mpsc::Sender<Outcome>,
    ) -> Result<bool, ProtocolFailure> {
        // The core defines no host-to-provider streams.
        if frame.kind != CONTROL {
            return Err(ProtocolFailure::Input);
        }
        let message = decode_strict_json(&frame.payload).map_err(|_| ProtocolFailure::Input)?;
        match message.get("kind").and_then(Value::as_str) {
            Some("request") => {}
            Some("event") => {
                self.event(&message, writer).await?;
                return Ok(false);
            }
            _ => return Err(ProtocolFailure::Input),
        }
        let request = Request::parse(&frame.payload).map_err(|_| ProtocolFailure::Input)?;
        // Reusing an outstanding request ID is fatal (v1 §6).
        if self.active.contains_key(&request.id) {
            return Err(ProtocolFailure::Input);
        }
        let id = request.id.clone();
        match request.method.as_str() {
            "protocol.hello" => {
                let error = WireError::new("invalid_state", "protocol hello was already completed");
                write_error(writer, &id, &error).await?;
            }
            "session.shutdown" => {
                if let Err(error) = require_empty_params(&request.params) {
                    write_error(writer, &id, &error).await?;
                    return Ok(false);
                }
                self.shutdown(writer).await?;
                write_result(writer, &id, json!({"accepted": true})).await?;
                return Ok(true);
            }
            "session.initialize" => match self.initialize(&request.params).await {
                Ok(result) => write_result(writer, &id, result).await?,
                Err(error) => write_error(writer, &id, &error).await?,
            },
            "synthesis.cancel" if self.mode == SessionMode::Runtime && self.state.is_some() => {
                self.cancel(&request, writer).await?;
            }
            "synthesis.start" if self.mode == SessionMode::Runtime && self.state.is_some() => {
                if let Err(error) = self.start(request, outcomes) {
                    write_error(writer, &id, &error).await?;
                }
            }
            _ => match self.immediate(&request) {
                Ok(result) => write_result(writer, &id, result).await?,
                Err(error) => write_error(writer, &id, &error).await?,
            },
        }
        Ok(false)
    }

    /// Requests answered at once, in the same order of checks as v1.
    fn immediate(&self, request: &Request) -> Result<Value, WireError> {
        let method = request.method.as_str();
        if self.mode == SessionMode::Inspect {
            let code = if is_runtime_method(method) || is_management_method(method) {
                "wrong_session"
            } else {
                "method_not_supported"
            };
            return Err(WireError::new(
                code,
                "method is unavailable in an inspect session",
            ));
        }
        let Some(state) = self.state.as_ref() else {
            return Err(WireError::new(
                "invalid_state",
                "session is not initialized",
            ));
        };
        match (self.mode, method) {
            (SessionMode::Runtime, "runtime.health") => {
                require_empty_params(&request.params)?;
                Ok(json!({"status": "ready"}))
            }
            (SessionMode::Management, "provider.validate") => {
                require_empty_params(&request.params)?;
                Ok(json!({"status": "ready", "issues": []}))
            }
            (SessionMode::Management, "catalog.items") => catalog_items(&request.params, state),
            (
                SessionMode::Management,
                "prepare.plan" | "prepare.apply" | "remove.plan" | "remove.apply" | "asset.import",
            ) => Err(WireError::new(
                "method_not_supported",
                "the engine and voice data are embedded in the provider",
            )),
            (SessionMode::Runtime, method) if is_management_method(method) => Err(WireError::new(
                "wrong_session",
                "management method is unavailable in a runtime session",
            )),
            (SessionMode::Management, method) if is_runtime_method(method) => Err(WireError::new(
                "wrong_session",
                "runtime method is unavailable in a management session",
            )),
            _ => Err(WireError::new(
                "method_not_supported",
                "unknown protocol method",
            )),
        }
    }

    /// v1's initialization plus `slots` and, for runtime sessions,
    /// `initial_stream_window_bytes` (SPEC-V2 §8.2).
    async fn initialize(&mut self, params: &Map<String, Value>) -> Result<Value, WireError> {
        if self.mode == SessionMode::Inspect {
            return Err(WireError::new(
                "wrong_session",
                "inspect sessions cannot be initialized",
            ));
        }
        if self.state.is_some() {
            return Err(WireError::new(
                "invalid_state",
                "session is already initialized",
            ));
        }
        let mut params = params.clone();
        let (class, maximum) = if self.mode == SessionMode::Runtime {
            ("synthesis", MAX_SYNTHESIS_SLOTS)
        } else {
            ("management", MAX_MANAGEMENT_SLOTS)
        };
        let requested = requested_slots(params.remove("slots"), class)?;
        let granted = requested.min(maximum);
        if self.mode == SessionMode::Runtime {
            self.window = match params.remove("initial_stream_window_bytes") {
                None => DEFAULT_WINDOW,
                Some(value) => value
                    .as_u64()
                    .filter(|window| (MIN_WINDOW..=MAX_WINDOW).contains(window))
                    .ok_or_else(|| {
                        WireError::new("invalid_message", "initial stream window is out of range")
                    })?,
            };
            let state = initialize_runtime(&params).await?;
            let schema = utterance_options_schema();
            let digest = utterance_schema_digest(&schema)
                .map_err(|_| WireError::new("internal", "utterance schema digest failed"))?;
            self.state = Some(state);
            self.synthesis_slots = granted;
            Ok(json!({
                "ready": true,
                "audio_deliveries": [{"mode": "complete", "format": WAV_FORMAT}],
                "utterance_options_schema": schema,
                "utterance_options_schema_digest": digest,
                "slots": {"synthesis": granted}
            }))
        } else {
            self.state = Some(initialize_management(&params).await?);
            Ok(json!({"ready": true, "slots": {"management": granted}}))
        }
    }

    fn start(
        &mut self,
        request: Request,
        outcomes: &mpsc::Sender<Outcome>,
    ) -> Result<(), WireError> {
        let state = self.state.as_ref().expect("checked by the caller");
        let job = SynthesisJob::validate(&request.params, state)?;
        if self.active.len() >= self.synthesis_slots as usize {
            return Err(WireError::new("busy", "every synthesis slot is in use"));
        }
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let outcomes = outcomes.clone();
        let id = request.id.clone();
        let task = tokio::spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || job.run(&worker_cancellation))
                .await
                .unwrap_or(Err(EngineError::Failed));
            let _ = outcomes.send((id, outcome)).await;
        });
        self.active.insert(
            request.id,
            Active {
                cancellation,
                cancelled: false,
                task: Some(task),
                audio: None,
            },
        );
        Ok(())
    }

    /// A worker finished: open the audio stream and send what credit allows.
    async fn finished<W: AsyncWrite + Unpin>(
        &mut self,
        id: &str,
        outcome: Result<SynthesizedAudio, EngineError>,
        writer: &mut W,
    ) -> Result<(), ProtocolFailure> {
        let Some(active) = self.active.get_mut(id) else {
            return Ok(());
        };
        active.task = None;
        if active.cancelled {
            self.active.remove(id);
            return write_error(writer, id, &cancelled()).await;
        }
        let audio = match outcome {
            Ok(audio) => audio,
            Err(error) => {
                self.active.remove(id);
                return write_error(writer, id, &map_synthesis_error(&error)).await;
            }
        };
        let stream = self.next_stream;
        self.next_stream = self
            .next_stream
            .checked_add(2)
            .ok_or(ProtocolFailure::Output)?;
        write_control(
            writer,
            &json!({"kind":"event","event":"stream.open","params":{
                "stream": stream,
                "request_id": id,
                "content": {
                    "type": "audio",
                    "mode": "complete",
                    "format": WAV_FORMAT,
                    "sample_rate_hz": audio.metadata.sample_rate_hz,
                    "channels": audio.metadata.channels,
                    "byte_length": audio.bytes.len()
                }
            }}),
        )
        .await?;
        active.audio = Some(Outgoing {
            stream,
            bytes: audio.bytes,
            sent: 0,
            credit: self.window,
        });
        self.pump(id, writer).await
    }

    /// Sends as much audio as credit allows; after the last byte, the result.
    async fn pump<W: AsyncWrite + Unpin>(
        &mut self,
        id: &str,
        writer: &mut W,
    ) -> Result<(), ProtocolFailure> {
        let Some(audio) = self
            .active
            .get_mut(id)
            .and_then(|active| active.audio.as_mut())
        else {
            return Ok(());
        };
        while audio.sent < audio.bytes.len() && audio.credit > 0 {
            let remaining = audio.bytes.len() - audio.sent;
            let credit = usize::try_from(audio.credit).unwrap_or(usize::MAX);
            let length = remaining.min(credit).min(MAX_DATA_BYTES);
            let last = length == remaining;
            let piece = &audio.bytes[audio.sent..audio.sent + length];
            write_frame(
                writer,
                DATA,
                if last { END } else { 0 },
                audio.stream,
                piece,
            )
            .await?;
            audio.sent += length;
            audio.credit -= length as u64;
        }
        if audio.sent == audio.bytes.len() {
            let stream = audio.stream;
            self.active.remove(id);
            write_result(writer, id, json!({"audio": {"stream": stream}})).await?;
        }
        Ok(())
    }

    /// `stream.credit` tops a stream up; other events are ignored (v1 §6).
    async fn event<W: AsyncWrite + Unpin>(
        &mut self,
        message: &Value,
        writer: &mut W,
    ) -> Result<(), ProtocolFailure> {
        if message.get("event").and_then(Value::as_str) != Some("stream.credit") {
            return Ok(());
        }
        let params = &message["params"];
        let stream = params["stream"].as_u64().ok_or(ProtocolFailure::Input)?;
        let bytes = params["bytes"]
            .as_u64()
            .filter(|bytes| (1..=MAX_GRANT).contains(bytes))
            .ok_or(ProtocolFailure::Input)?;
        // A grant for a stream that has ended is ignored (SPEC-V2 §6).
        let Some((id, audio)) = self.active.iter_mut().find_map(|(id, active)| {
            active
                .audio
                .as_mut()
                .filter(|audio| u64::from(audio.stream) == stream)
                .map(|audio| (id.clone(), audio))
        }) else {
            return Ok(());
        };
        audio.credit = audio.credit.saturating_add(bytes);
        self.pump(&id, writer).await
    }

    /// `ABORT`, then the cancel response, then `cancelled` (SPEC-V2 §11).
    async fn cancel<W: AsyncWrite + Unpin>(
        &mut self,
        request: &Request,
        writer: &mut W,
    ) -> Result<(), ProtocolFailure> {
        let params: CancelParams = match decode_params(&request.params) {
            Ok(params) => params,
            Err(error) => return write_error(writer, &request.id, &error).await,
        };
        let target = params.request_id;
        let Some(active) = self.active.get_mut(&target) else {
            return write_result(writer, &request.id, json!({"accepted": false})).await;
        };
        if !active.cancelled {
            active.cancelled = true;
            active.cancellation.cancel();
            if let Some(audio) = active.audio.take() {
                write_frame(writer, DATA, ABORT, audio.stream, &[]).await?;
            }
        }
        let worker_done = active.task.is_none();
        write_result(writer, &request.id, json!({"accepted": true})).await?;
        if worker_done {
            // Its audio was waiting for credit; nothing more will arrive.
            self.active.remove(&target);
            write_error(writer, &target, &cancelled()).await?;
        }
        Ok(())
    }

    /// Shutdown ends every active synthesis first (SPEC-V2 §12).
    async fn shutdown<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
    ) -> Result<(), ProtocolFailure> {
        let active = std::mem::take(&mut self.active);
        for (id, mut active) in active {
            active.cancellation.cancel();
            if let Some(audio) = active.audio.take() {
                write_frame(writer, DATA, ABORT, audio.stream, &[]).await?;
            }
            stop_worker(active.task.take()).await?;
            write_error(
                writer,
                &id,
                &WireError::new("cancelled", "synthesis was cancelled by shutdown"),
            )
            .await?;
        }
        Ok(())
    }

    /// End of input or a fatal error: stop every worker.
    async fn stop_all(&mut self) -> Result<(), ProtocolFailure> {
        let mut result = Ok(());
        for (_, mut active) in std::mem::take(&mut self.active) {
            active.cancellation.cancel();
            if let Err(error) = stop_worker(active.task.take()).await {
                result = Err(error);
            }
        }
        result
    }
}

/// Waits for a cancelled worker; killing its process takes milliseconds.
async fn stop_worker(task: Option<JoinHandle<()>>) -> Result<(), ProtocolFailure> {
    let Some(mut task) = task else {
        return Ok(());
    };
    if tokio::time::timeout(CANCELLATION_GRACE, &mut task)
        .await
        .is_err()
    {
        task.abort();
        return Err(ProtocolFailure::Task);
    }
    Ok(())
}

/// The host's wish for one class; omitted means 1 (SPEC-V2 §8.2). A class
/// that does not exist in the session is `invalid_message` (§9).
fn requested_slots(slots: Option<Value>, class: &str) -> Result<u32, WireError> {
    let invalid = || WireError::new("invalid_message", "slots request is invalid");
    let Some(slots) = slots else {
        return Ok(1);
    };
    let slots = slots.as_object().ok_or_else(invalid)?;
    if slots.keys().any(|name| name != class) {
        return Err(WireError::new(
            "invalid_message",
            format!("only the {class} slot class exists in this session"),
        ));
    }
    match slots.get(class) {
        None => Ok(1),
        Some(value) => value
            .as_u64()
            .filter(|count| (1..=MAX_SAFE_JSON_INTEGER).contains(count))
            .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
            .ok_or_else(invalid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_requests_default_to_one_and_reject_other_classes() {
        assert_eq!(requested_slots(None, "synthesis").unwrap(), 1);
        assert_eq!(requested_slots(Some(json!({})), "synthesis").unwrap(), 1);
        assert_eq!(
            requested_slots(Some(json!({"synthesis": 9})), "synthesis").unwrap(),
            9
        );
        assert!(requested_slots(Some(json!({"synthesis": 0})), "synthesis").is_err());
        assert!(requested_slots(Some(json!({"management": 1})), "synthesis").is_err());
        assert!(requested_slots(Some(json!([1])), "synthesis").is_err());
    }

    #[tokio::test]
    async fn frames_are_validated_before_use() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, DATA, END, 3, b"abc").await.unwrap();
        let frame = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
        assert_eq!(frame.kind, DATA);
        assert_eq!(frame.payload, b"abc");
        // A control frame on a stream, ABORT with a payload, both flags.
        for (kind, flags, stream, payload) in [
            (CONTROL, 0, 1, &b"{}"[..]),
            (DATA, ABORT, 1, &b"x"[..]),
            (DATA, END | ABORT, 1, &b""[..]),
            (DATA, 0, 0, &b"x"[..]),
        ] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, kind, flags, stream, payload)
                .await
                .unwrap();
            assert!(read_frame(&mut bytes.as_slice()).await.is_err());
        }
        assert!(read_frame(&mut &b""[..]).await.unwrap().is_none());
    }
}
