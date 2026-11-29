use std::io::{Read, Write};
use std::process::Command;

use lzma_rust2::{XzOptions, XzReader, XzWriter};

#[path = "../../xcmd-compressed/tests/common/mod.rs"]
mod common;

const EXTENSION: &str = "xz";
const ALTERNATE: &str = "txz";
const PREFIX: &[u8] = b"\xfd7zXZ\0";
const OTHER_EXTENSION: &str = "gz";
const OTHER_PREFIX: &[u8] = b"\x1f\x8b";

fn command(name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-xz"));
    command.env("XCMD_CONTAINER_NAME", name);
    command
}

fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut writer = XzWriter::new(Vec::new(), XzOptions::with_preset(3)).unwrap();
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn decode(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    XzReader::new(bytes, true).read_to_end(&mut output).unwrap();
    output
}
