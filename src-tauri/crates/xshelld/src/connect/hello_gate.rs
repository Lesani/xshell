//! The SSH bridge's look at the first frame it relays (ADR-0023, review F6): a remote
//! Desktop's hello. The bridge says that the connection comes through it, by adding the
//! capability `link.bridged` (whatever this executable is called, the Daemon then treats the
//! connection as bridged), and refuses a hello that asks for the agent surface itself: that
//! surface is this Host's own and never reached over SSH. Everything after the first frame
//! passes unchanged. Platform-independent, so it is tested on every OS.

use serde_json::Value;
use xshell_protocol::cap::{AGENT_SURFACE, LINK_BRIDGED};
use xshell_protocol::frame::{encode_json, KIND_JSON};
use xshell_protocol::msg::{encode_msg, ServerMsg};

/// A first frame larger than this is passed on unread (the Daemon refuses it).
const HELLO_MAX: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct HelloGate {
    buf: Vec<u8>,
    done: bool,
}

impl HelloGate {
    /// The bytes to forward to the Daemon for `bytes` read from the remote side (possibly
    /// none yet); `Err` with the frame to answer the remote side with, and the bridge ends.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>, Vec<u8>> {
        if self.done {
            return Ok(bytes.to_vec());
        }
        self.buf.extend_from_slice(bytes);
        if self.buf.len() < 4 {
            return Ok(Vec::new());
        }
        let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len == 0 || len > HELLO_MAX {
            self.done = true;
            return Ok(std::mem::take(&mut self.buf));
        }
        if self.buf.len() < 4 + len {
            return Ok(Vec::new());
        }
        self.done = true;
        let buf = std::mem::take(&mut self.buf);
        let (first, rest) = buf.split_at(4 + len);
        let mut out = match hello(first[4], &first[5..]) {
            Some(Ok(frame)) => frame,
            Some(Err(refusal)) => return Err(refusal),
            None => first.to_vec(),
        };
        out.extend_from_slice(rest);
        Ok(out)
    }
}

/// A hello, marked as bridged; its refusal when it asks for the agent surface; `None` when
/// the frame is no hello (the Daemon answers that).
fn hello(kind: u8, payload: &[u8]) -> Option<Result<Vec<u8>, Vec<u8>>> {
    if kind != KIND_JSON {
        return None;
    }
    let mut v: Value = serde_json::from_slice(payload).ok()?;
    if v.get("t").and_then(Value::as_str) != Some("hello") {
        return None;
    }
    let caps = v
        .as_object_mut()?
        .entry("capabilities")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()?;
    if caps.iter().any(|c| c.as_str() == Some(AGENT_SURFACE)) {
        let msg = ServerMsg::Error {
            code: "not_local".into(),
            message: "the agent surface is served on the Host's own socket only, not over SSH"
                .into(),
        };
        return Some(Err(encode_msg(&msg, None).ok()?));
    }
    if !caps.iter().any(|c| c.as_str() == Some(LINK_BRIDGED)) {
        caps.push(Value::String(LINK_BRIDGED.into()));
    }
    let mut out = Vec::new();
    encode_json(&serde_json::to_vec(&v).ok()?, &mut out).ok()?;
    Some(Ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xshell_protocol::frame::{Frame, FrameDecoder};

    use xshell_protocol::msg::{ClientMsg, Hello, ProtocolRange};

    fn frame(v: Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode_json(&serde_json::to_vec(&v).unwrap(), &mut out).unwrap();
        out
    }

    /// A hello as a Desktop encodes it.
    fn hello_frame(caps: &[&str]) -> Vec<u8> {
        encode_msg(
            &ClientMsg::Hello(Hello {
                protocol: ProtocolRange { min: 1, max: 1 },
                version: "x".into(),
                capabilities: caps.iter().map(|c| c.to_string()).collect(),
                build: None,
                desktop: None,
            }),
            None,
        )
        .unwrap()
    }

    fn first_json(bytes: &[u8]) -> Value {
        let mut d = FrameDecoder::new();
        d.feed(bytes);
        match d.next_frame().unwrap().unwrap() {
            Frame::Json(j) => serde_json::from_slice(&j).unwrap(),
            f => panic!("{f:?}"),
        }
    }

    #[test]
    fn a_relayed_hello_is_marked_and_the_rest_passes() {
        let hello = hello_frame(&["term"]);
        let next = frame(serde_json::json!({"t": "term.list", "id": 1}));
        let mut all = hello.clone();
        all.extend(&next);
        // Byte by byte: nothing goes on before the whole hello is in.
        let mut g = HelloGate::default();
        let mut out = Vec::new();
        for b in &all {
            out.extend(g.feed(std::slice::from_ref(b)).unwrap());
        }
        let v = first_json(&out);
        assert_eq!(
            v["capabilities"],
            serde_json::json!(["term", "link.bridged"])
        );
        assert!(out.ends_with(&next));
        assert_eq!(g.feed(b"tail").unwrap(), b"tail");
    }

    #[test]
    fn a_relayed_hello_that_asks_for_the_agent_surface_is_refused() {
        let refusal = HelloGate::default()
            .feed(&hello_frame(&["agent.surface"]))
            .unwrap_err();
        let v = first_json(&refusal);
        assert_eq!(
            (v["t"].as_str(), v["code"].as_str()),
            (Some("error"), Some("not_local"))
        );
    }
}
