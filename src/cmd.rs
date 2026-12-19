//! Running external Windows tools and decoding their (possibly GBK) output.

use crate::sys;
use std::ffi::OsStr;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    /// stdout and stderr combined, trimmed.
    pub fn text(&self) -> String {
        let a = self.stdout.trim();
        let b = self.stderr.trim();
        match (a.is_empty(), b.is_empty()) {
            (true, true) => String::new(),
            (false, true) => a.to_string(),
            (true, false) => b.to_string(),
            (false, false) => {
                if a.contains(b) {
                    a.to_string()
                } else {
                    format!("{a}\n{b}")
                }
            }
        }
    }
}

/// Decode console output: UTF-16LE (some Windows tools output wide chars even to pipes),
/// UTF-8 when valid, otherwise GBK/CP936.
pub fn decode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    // UTF-16 with BOM
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // BOM-less UTF-16LE: output of wide-char console tools. ASCII characters appear as
    // (byte, 0x00) pairs, so look for a significant fraction of zero high bytes.
    // Must be checked before UTF-8, because NUL is valid UTF-8.
    if bytes.len() >= 4 && bytes.len() % 2 == 0 {
        let pairs = bytes.len() / 2;
        let mut ascii_pairs = 0usize;
        let mut odd_nuls = 0usize;
        for pair in bytes.chunks_exact(2) {
            if pair[1] == 0 {
                odd_nuls += 1;
                if (0x09..=0x7E).contains(&pair[0]) {
                    ascii_pairs += 1;
                }
            }
        }
        if odd_nuls > pairs / 3
            || (ascii_pairs >= 4 && ascii_pairs * 3 >= pairs)
        {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (cow, _, _) = encoding_rs::GBK.decode(bytes);
    cow.into_owned()
}

/// Run a command with a hard timeout. On timeout the child is killed and an error is returned.
/// stdout/stderr are drained on separate threads so a chatty child can never block on a full pipe.
pub fn run_timeout<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    timeout: Duration,
) -> Result<Output, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::hide_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {program}: {e}"))?;

    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();

    let out_buf_w = out_buf.clone();
    let out_thread = std::thread::spawn(move || {
        let mut tmp = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut tmp);
        }
        if let Ok(mut buf) = out_buf_w.lock() {
            *buf = tmp;
        }
    });
    let err_buf_w = err_buf.clone();
    let err_thread = std::thread::spawn(move || {
        let mut tmp = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut tmp);
        }
        if let Ok(mut buf) = err_buf_w.lock() {
            *buf = tmp;
        }
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} 执行超时（{} 秒），已终止",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("等待 {program} 结束失败: {e}"));
            }
        }
    };

    // Never block indefinitely on pipe EOF (a leaked grandchild could keep the pipe open).
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !(out_thread.is_finished() && err_thread.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let stdout_bytes = out_buf.lock().map(|b| b.clone()).unwrap_or_default();
    let stderr_bytes = err_buf.lock().map(|b| b.clone()).unwrap_or_default();
    Ok(Output {
        code: status.code().unwrap_or(-1),
        stdout: decode(&stdout_bytes),
        stderr: decode(&stderr_bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_and_gbk() {
        assert_eq!(decode("已启用".as_bytes()), "已启用");
        // "已启用" encoded in GBK
        assert_eq!(decode(&[0xD2, 0xD1, 0xC6, 0xF4, 0xD3, 0xC3]), "已启用");
    }

    #[test]
    fn decodes_utf16le_output() {
        // Realistic manage-bde style output as BOM-less UTF-16LE (ASCII + Chinese)
        let text = "BitLocker 保护状态: 保护已关闭\r\n";
        let utf16: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode(&utf16), text);
        // With BOM
        let mut with_bom = vec![0xFF, 0xFE];
        with_bom.extend_from_slice(&utf16);
        assert_eq!(decode(&with_bom), text);
    }

    #[test]
    fn output_combines_streams() {
        let o = Output {
            code: 0,
            stdout: "hello".into(),
            stderr: "world".into(),
        };
        assert_eq!(o.text(), "hello\nworld");
    }

    #[test]
    fn timeout_kills_hung_child() {
        // ping to localhost with 10 pings normally takes ~9s; timeout should kill it quickly.
        let start = std::time::Instant::now();
        let res = run_timeout(
            "cmd.exe",
            &["/C", "ping -n 10 127.0.0.1 >nul"],
            Duration::from_millis(400),
        );
        assert!(res.is_err());
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}
