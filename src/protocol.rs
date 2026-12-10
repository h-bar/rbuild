use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

pub const REQUEST: u8 = 1;
pub const STDIN: u8 = 2;
pub const STDIN_EOF: u8 = 3;
pub const SIGNAL: u8 = 4;
pub const RESIZE: u8 = 5;
pub const STDOUT: u8 = 17;
pub const STDERR: u8 = 18;
pub const RESPONSE: u8 = 19;
pub const TTY: u8 = 20;
pub const STDIN_CREDIT: u8 = 21;

// Bulk I/O is sent in chunks. Bound the allocation for a single frame.
const MAX_FRAME_SIZE: usize = 64 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub enum WorkerRequest {
    Prepare {
        root: Option<String>,
        #[serde(default)]
        project: String,
    },
    Run {
        request: RunRequest,
    },
    Cleanup {
        base: String,
        root: String,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RunRequest {
    pub root: String,
    #[serde(default)]
    pub cache_root: Option<String>,
    /// Platform of the client executable, used only as a native tool fallback.
    #[serde(default)]
    pub client_target: Option<String>,
    pub cwd: String,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub terminal: TerminalState,
    /// When set, the remote worker builds a runnable Cargo artifact and returns
    /// its project-relative path so the local client can execute it natively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_run: Option<CargoRunOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CargoRunOptions {
    pub example: bool,
    pub target_name: Option<String>,
    pub package: Option<String>,
    pub message_format: CargoMessageFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CargoMessageFormat {
    /// Worker appends `--message-format=json-render-diagnostics` and captures JSON stdout privately.
    InjectJson,
    /// User requested a JSON `--message-format`; worker parses stdout JSON and also relays it.
    UserJson,
    /// User requested a non-JSON `--message-format` (such as `short`); worker relays stdout and
    /// resolves the executable from the Cargo layout and manifest.
    NonJson,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RunArtifact {
    /// Executable path relative to the project root.
    pub executable: String,
    /// Package manifest directory relative to the project root.
    pub manifest_dir: String,
    /// Dynamic library search directories relative to the project root.
    #[serde(default)]
    pub library_dirs: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TerminalState {
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    pub rows: u16,
    pub cols: u16,
    pub term: Option<String>,
}

impl Default for TerminalState {
    fn default() -> Self {
        Self {
            stdin_tty: false,
            stdout_tty: false,
            stderr_tty: false,
            rows: 24,
            cols: 80,
            term: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum WorkerResponse {
    Prepared {
        base: String,
        root: String,
        cache_root: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        executable: Option<String>,
    },
    Cleaned,
    Finished {
        exit_code: i32,
        files: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_artifact: Option<RunArtifact>,
    },
    Error {
        phase: String,
        message: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExcludedPath {
    pub path: Vec<u8>,
    pub directory: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Frame>> {
    FrameReader::default().read(reader)
}

#[derive(Debug, Default)]
pub struct FrameReader {
    header: [u8; 5],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
}

impl FrameReader {
    pub fn read<R: Read>(&mut self, reader: &mut R) -> io::Result<Option<Frame>> {
        if self.header_read < self.header.len() {
            while self.header_read < self.header.len() {
                let count = read_part(reader, &mut self.header[self.header_read..])?;
                if count == 0 {
                    if self.header_read == 0 {
                        return Ok(None);
                    }
                    return Err(truncated_frame());
                }
                self.header_read += count;
            }
            let [_, a, b, c, d] = self.header;
            let length = u32::from_be_bytes([a, b, c, d]) as usize;
            if length > MAX_FRAME_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame is too large",
                ));
            }
            self.payload.resize(length, 0);
        }

        while self.payload_read < self.payload.len() {
            let count = read_part(reader, &mut self.payload[self.payload_read..])?;
            if count == 0 {
                return Err(truncated_frame());
            }
            self.payload_read += count;
        }

        self.header_read = 0;
        self.payload_read = 0;
        Ok(Some(Frame {
            kind: self.header[0],
            payload: std::mem::take(&mut self.payload),
        }))
    }
}

fn read_part(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

fn truncated_frame() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame")
}

pub fn write_frame<W: Write>(writer: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame is too large",
        ));
    }
    let mut header = [kind, 0, 0, 0, 0];
    header[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    writer.write_all(&header)?;
    writer.write_all(payload)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_preserve_binary_data_and_empty_payloads() {
        let mut wire = Vec::new();
        write_frame(&mut wire, STDERR, &[0xff, 0, b'\n']).unwrap();
        write_frame(&mut wire, STDIN_EOF, &[]).unwrap();
        let mut wire = wire.as_slice();

        let frame = read_frame(&mut wire).unwrap().unwrap();
        assert_eq!(frame.kind, STDERR);
        assert_eq!(frame.payload, [0xff, 0, b'\n']);
        assert_eq!(read_frame(&mut wire).unwrap().unwrap().kind, STDIN_EOF);
        assert!(read_frame(&mut wire).unwrap().is_none());
    }

    #[test]
    fn truncated_frames_are_errors() {
        for mut wire in [&[STDOUT][..], &[STDOUT, 0, 0, 0, 2, b'a'][..]] {
            assert_eq!(
                read_frame(&mut wire).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn incremental_reader_keeps_header_and_body_after_would_block() {
        struct Blocked;
        impl Read for Blocked {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }

        let mut reader = FrameReader::default();
        let mut wire = Vec::new();
        write_frame(&mut wire, STDIN, b"abc").unwrap();
        for bytes in [&wire[..2], &wire[2..6]] {
            let result = reader.read(&mut bytes.chain(Blocked));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }
        let frame = reader.read(&mut &wire[6..]).unwrap().unwrap();
        assert_eq!(
            frame,
            Frame {
                kind: STDIN,
                payload: b"abc".to_vec()
            }
        );
        assert!(reader.read(&mut &[][..]).unwrap().is_none());
    }
}
