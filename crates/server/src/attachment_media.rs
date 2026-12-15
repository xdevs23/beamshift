// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use beamshift_contracts::{SNIFF_HEADER_BYTES, sniff_attachment_media_type};

pub fn sniff_file_media_type(file: &mut File, file_name: &str) -> io::Result<&'static str> {
    let mut header = [0_u8; SNIFF_HEADER_BYTES];
    let mut filled = 0_usize;
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    let pos = file.seek(SeekFrom::Start(0))?;
    if pos != 0 {
        return Err(io::Error::other(
            "failed to rewind attachment after sniffing",
        ));
    }
    Ok(sniff_attachment_media_type(file_name, &header[..filled]))
}
