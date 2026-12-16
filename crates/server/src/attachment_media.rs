// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use beamshift_contracts::{
    SNIFF_HEADER_BYTES, sniff_attachment_media_type, sniff_draft_media_type,
};

pub struct SniffedFileHeader {
    pub media_type: &'static str,
    pub header_has_nul: bool,
}

pub fn sniff_file_media_type(file: &mut File, file_name: &str) -> io::Result<&'static str> {
    Ok(sniff_attachment_header(file, file_name)?.media_type)
}

pub fn sniff_attachment_header(file: &mut File, file_name: &str) -> io::Result<SniffedFileHeader> {
    sniff_file_header(file, file_name, sniff_attachment_media_type)
}

pub fn sniff_draft_header(file: &mut File, file_name: &str) -> io::Result<SniffedFileHeader> {
    sniff_file_header(file, file_name, sniff_draft_media_type)
}

fn sniff_file_header(
    file: &mut File,
    file_name: &str,
    classify: fn(&str, &[u8]) -> &'static str,
) -> io::Result<SniffedFileHeader> {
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
        return Err(io::Error::other("failed to rewind file after sniffing"));
    }
    let slice = &header[..filled];
    Ok(SniffedFileHeader {
        media_type: classify(file_name, slice),
        header_has_nul: slice.contains(&0),
    })
}
