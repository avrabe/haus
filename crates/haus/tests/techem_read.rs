//! `haus techem-read`, the process the Heizung upload reads PDFs in
//! (REQ-TECHEM-002). Building this test also builds the haus binary that
//! the unit tests of the upload start.

use std::io::Write;
use std::process::{Command, Stdio};

fn read(input: &[u8]) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_haus"))
        .arg("techem-read")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = c.stdin.take().unwrap().write_all(input);
    c.wait_with_output().unwrap()
}

// rivet: verifies REQ-TECHEM-002
#[test]
fn what_is_not_a_pdf_is_refused() {
    let o = read(b"hello");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&o.stderr).trim(), "not a PDF");
    assert!(o.stdout.is_empty());
}

#[test]
fn a_file_over_the_limit_is_refused() {
    let o = read(&vec![b'%'; 3 * 1024 * 1024]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&o.stderr).trim(), "too large");
}
