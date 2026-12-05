use std::io::{Read, Write};
use std::process::Command;
use std::time::Duration;

use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression, GzBuilder};
use xcmd_protocol::{Request, Response};

#[path = "../../xcmd-compressed/tests/common/mod.rs"]
mod common;

const EXTENSION: &str = "gz";
const ALTERNATE: &str = "tgz";
const PREFIX: &[u8] = b"\x1f\x8b";
const OTHER_EXTENSION: &str = "xz";
const OTHER_PREFIX: &[u8] = b"\xfd7zXZ\0";

fn command(name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-gz"));
    command.env("XCMD_CONTAINER_NAME", name);
    command
}

fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut writer = GzBuilder::new()
        .mtime(123)
        .filename("original")
        .write(Vec::new(), Compression::default());
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn decode(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    MultiGzDecoder::new(bytes).read_to_end(&mut output).unwrap();
    output
}

#[test]
fn preserves_gzip_header_when_rewriting() {
    let host = common::start("file.gz", &encode(b"old"));
    let rewritten = common::replace(&host, "file", b"old", b"new data");
    let decoder = flate2::bufread::GzDecoder::new(&rewritten[..]);
    let header = decoder.header().unwrap();
    assert_eq!(header.mtime(), 123);
    assert_eq!(header.filename(), Some(b"original".as_slice()));
}

#[test]
fn concatenated_gzip_reads_but_does_not_discard_member_metadata_on_edit() {
    let mut first = GzEncoder::new(Vec::new(), Compression::default());
    first.write_all(b"one").unwrap();
    let mut bytes = first.finish().unwrap();
    bytes.extend(encode(b"two"));
    let host = common::start("file.gz", &bytes);
    assert_eq!(common::read(&host, "/file"), b"onetwo");
    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![],
            inputs: vec![],
        })
        .unwrap();
    replies.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::ContainerCommit { id }).unwrap();
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::Error { .. }
    ));
}

#[test]
fn a_new_one_file_stream_keeps_its_name_and_time_in_the_header() {
    let meta = xcmd_protocol::EntryMeta { mtime: Some(1_700_000_000), ..Default::default() };
    let change = xcmd_protocol::ContainerChange::AddFile { path: "notes.txt".into(), input: 0, meta };
    let bytes = common::create("notes.txt.gz", vec![change], &[b"text"], None).unwrap();
    let decoder = flate2::bufread::GzDecoder::new(&bytes[..]);
    let header = decoder.header().unwrap();
    assert_eq!(header.filename(), Some(b"notes.txt".as_slice()));
    assert_eq!(header.mtime(), 1_700_000_000);
}
