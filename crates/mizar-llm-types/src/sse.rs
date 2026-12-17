use std::io::{self, Write};

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    scan_from: usize,
    fields: EventFields,
}

#[derive(Default)]
struct EventFields {
    event: Option<String>,
    data: Option<String>,
    id: Option<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8], mut on_activity: impl FnMut()) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();

        let mut start = 0;
        for offset in memchr::memchr_iter(b'\n', &self.buf[self.scan_from..]) {
            let end = self.scan_from + offset;
            if let Some(ev) = self
                .fields
                .process_line(&self.buf[start..end], &mut on_activity)
            {
                out.push(ev);
            }
            start = end + 1;
        }
        if start != 0 {
            self.buf.drain(..start);
        }
        self.scan_from = self.buf.len();
        out
    }

    pub fn finish(&mut self, mut on_activity: impl FnMut()) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            if let Some(ev) = self.fields.process_line(&rest, &mut on_activity) {
                out.push(ev);
            }
        }
        self.scan_from = 0;
        if let Some(ev) = self.fields.flush_event() {
            out.push(ev);
        }
        out
    }
}

impl EventFields {
    fn process_line(&mut self, bytes: &[u8], on_activity: &mut impl FnMut()) -> Option<SseEvent> {
        let line = String::from_utf8_lossy(bytes.strip_suffix(b"\r").unwrap_or(bytes));
        if line.is_empty() {
            return self.flush_event();
        }
        on_activity();
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_ref(), ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            },
            "id" if !value.contains('\0') => self.id = Some(value.to_string()),
            _ => {}
        }
        None
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        let id = self.id.take();
        let data = self.data.take();
        if data.is_none() && event.is_none() {
            return None;
        }
        Some(SseEvent {
            event,
            data: data.unwrap_or_default(),
            id,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Fnv128(u128);

impl Default for Fnv128 {
    fn default() -> Self {
        Self(0x6c62272e07bb0142_62b821756295c58d)
    }
}

impl Fnv128 {
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u128::from(byte);
            self.0 = self.0.wrapping_mul(0x0000000001000000_000000000000013b);
        }
    }

    pub fn digest(self) -> String {
        format!("{:032x}", self.0)
    }
}

impl Write for Fnv128 {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn prefix_digest(value: &Value) -> String {
    let mut hash = Fnv128::default();
    serde_json::to_writer(&mut hash, value).expect("writing a JSON value to FNV is infallible");
    hash.digest()
}
