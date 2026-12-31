// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::protocol::{
    AskpassSocketRequest, AskpassSocketResponse, MAX_SOCKET_LINE_BYTES, MAX_TOKEN_FILE_BYTES,
    SecretValue, read_bounded_line,
};

pub(crate) const ASKPASS_BIN_NAME: &str = "beamshift-git-askpass";
pub(crate) const ENV_SOCKET_PATH: &str = "BEAMSHIFT_GIT_ASKPASS_SOCKET";
pub(crate) const ENV_TOKEN_FILE: &str = "BEAMSHIFT_GIT_ASKPASS_TOKEN_FILE";
const ENV_SSH_ASKPASS_PROMPT: &str = "SSH_ASKPASS_PROMPT";

#[derive(Debug)]
pub(crate) enum AskpassClientError {
    ReadToken { path: PathBuf, source: io::Error },
    EmptyToken,
    Connect { path: PathBuf, source: io::Error },
    EncodeRequest(serde_json::Error),
    WriteRequest(io::Error),
    ReadResponse(io::Error),
    EmptyResponse,
    DecodeResponse(serde_json::Error),
    WriteStdout(io::Error),
}

impl fmt::Display for AskpassClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadToken { path, .. } => {
                write!(formatter, "failed to read token file {}", path.display())
            }
            Self::EmptyToken => formatter.write_str("askpass token file is empty"),
            Self::Connect { path, .. } => {
                write!(formatter, "failed to connect to {}", path.display())
            }
            Self::EncodeRequest(_) => formatter.write_str("failed to encode askpass request"),
            Self::WriteRequest(_) => formatter.write_str("failed to send askpass request"),
            Self::ReadResponse(_) => formatter.write_str("failed to read askpass response"),
            Self::EmptyResponse => formatter.write_str("askpass broker closed connection"),
            Self::DecodeResponse(_) => formatter.write_str("failed to decode askpass response"),
            Self::WriteStdout(_) => formatter.write_str("failed to write askpass answer"),
        }
    }
}

impl Error for AskpassClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadToken { source, .. }
            | Self::Connect { source, .. }
            | Self::WriteRequest(source)
            | Self::ReadResponse(source)
            | Self::WriteStdout(source) => Some(source),
            Self::EncodeRequest(source) | Self::DecodeResponse(source) => Some(source),
            Self::EmptyToken | Self::EmptyResponse => None,
        }
    }
}

#[must_use]
pub(crate) fn is_askpass_invocation() -> bool {
    env::args_os()
        .next()
        .is_some_and(|arg0| is_askpass_arg0(arg0.as_os_str()))
}

#[must_use]
pub(crate) fn is_askpass_arg0(arg0: &OsStr) -> bool {
    Path::new(arg0).file_name() == Some(OsStr::new(ASKPASS_BIN_NAME))
}

#[must_use]
pub(crate) fn run_askpass_cli() -> ExitCode {
    let prompt = env::args_os()
        .nth(1)
        .map_or_else(String::new, |value| value.to_string_lossy().into_owned());
    let ssh_askpass_prompt = env::var(ENV_SSH_ASKPASS_PROMPT).ok();
    let Some(socket_path) = env::var_os(ENV_SOCKET_PATH).map(PathBuf::from) else {
        return ExitCode::FAILURE;
    };
    let Some(token_file) = env::var_os(ENV_TOKEN_FILE).map(PathBuf::from) else {
        return ExitCode::FAILURE;
    };

    let stdout = io::stdout();
    let mut handle = stdout.lock();
    match run_askpass_client(
        &socket_path,
        &token_file,
        &prompt,
        ssh_askpass_prompt.as_deref(),
        &mut handle,
    ) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            drop(writeln!(io::stderr(), "beamshift-git-askpass: {err}"));
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn run_askpass_client(
    socket_path: &Path,
    token_file: &Path,
    prompt: &str,
    ssh_askpass_prompt: Option<&str>,
    out: &mut dyn Write,
) -> Result<bool, AskpassClientError> {
    let token = read_token_file(token_file)?;
    let mut stream =
        UnixStream::connect(socket_path).map_err(|source| AskpassClientError::Connect {
            path: socket_path.to_path_buf(),
            source,
        })?;
    let request = AskpassSocketRequest {
        token: token.into_string(),
        prompt: prompt.to_owned(),
        ssh_askpass_prompt: ssh_askpass_prompt.map(str::to_owned),
    };
    let mut encoded = serde_json::to_vec(&request).map_err(AskpassClientError::EncodeRequest)?;
    encoded.push(b'\n');
    stream
        .write_all(&encoded)
        .and_then(|()| stream.flush())
        .map_err(AskpassClientError::WriteRequest)?;
    encoded.fill(0);

    let mut reader = BufReader::new(stream);
    let Some(line) = read_bounded_line(&mut reader, MAX_SOCKET_LINE_BYTES)
        .map_err(AskpassClientError::ReadResponse)?
    else {
        return Err(AskpassClientError::EmptyResponse);
    };
    let response: AskpassSocketResponse =
        serde_json::from_str(&line).map_err(AskpassClientError::DecodeResponse)?;

    match response {
        AskpassSocketResponse::Submit { value } => {
            let secret = SecretValue::from_string(value);
            let plain = secret.into_string();
            let write_result = out
                .write_all(plain.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush());
            let mut clear_buf = plain.into_bytes();
            clear_buf.fill(0);
            drop(clear_buf);
            write_result.map_err(AskpassClientError::WriteStdout)?;
            Ok(true)
        }
        AskpassSocketResponse::Cancel => Ok(false),
    }
}

fn read_token_file(path: &Path) -> Result<SecretValue, AskpassClientError> {
    let file = File::open(path).map_err(|source| AskpassClientError::ReadToken {
        path: path.to_path_buf(),
        source,
    })?;
    let mut raw = Vec::new();
    let limit = u64::try_from(MAX_TOKEN_FILE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read =
        file.take(limit)
            .read_to_end(&mut raw)
            .map_err(|source| AskpassClientError::ReadToken {
                path: path.to_path_buf(),
                source,
            })?;
    if read > MAX_TOKEN_FILE_BYTES {
        raw.fill(0);
        return Err(AskpassClientError::ReadToken {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "askpass token file exceeded size limit",
            ),
        });
    }
    let trimmed = String::from_utf8(raw)
        .map_err(|err| AskpassClientError::ReadToken {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })?
        .trim()
        .to_owned();
    if trimmed.is_empty() {
        return Err(AskpassClientError::EmptyToken);
    }
    Ok(SecretValue::from_string(trimmed))
}
