// SPDX-License-Identifier: AGPL-3.0-only

#[must_use]
pub(crate) fn build_interactive_ssh_command(inherited: Option<&str>) -> String {
    let Some(existing) = inherited.map(str::trim).filter(|value| !value.is_empty()) else {
        return String::from("ssh -o BatchMode=no -o StrictHostKeyChecking=ask");
    };

    let tokens = split_shell_preserving_quotes(existing);
    if tokens.is_empty() {
        return String::from("ssh -o BatchMode=no -o StrictHostKeyChecking=ask");
    }

    let mut filtered: Vec<String> = Vec::with_capacity(tokens.len() + 4);
    let mut idx = 0_usize;
    let mut has_strict_host_key = false;

    while idx < tokens.len() {
        let token = &tokens[idx];
        let unquoted = strip_outer_quotes(token);
        if unquoted == "-o"
            && let Some(next_token) = tokens.get(idx + 1)
        {
            let next_unquoted = strip_outer_quotes(next_token);
            if is_batch_mode_option(next_unquoted) {
                idx += 2;
                continue;
            }
            if is_strict_host_key_option(next_unquoted) {
                has_strict_host_key = true;
            }
            filtered.push(token.clone());
            filtered.push(next_token.clone());
            idx += 2;
            continue;
        }
        if let Some(opt_arg) = unquoted.strip_prefix("-o") {
            if is_batch_mode_option(opt_arg) {
                idx += 1;
                continue;
            }
            if is_strict_host_key_option(opt_arg) {
                has_strict_host_key = true;
            }
        }
        filtered.push(token.clone());
        idx += 1;
    }

    if filtered.is_empty() {
        return String::from("ssh -o BatchMode=no -o StrictHostKeyChecking=ask");
    }

    let leading_ssh = is_leading_ssh_binary(&filtered[0]);
    if leading_ssh {
        let mut out = Vec::with_capacity(filtered.len() + 4);
        out.push(filtered[0].clone());
        out.push(String::from("-o"));
        out.push(String::from("BatchMode=no"));
        out.extend(filtered.into_iter().skip(1));
        if !has_strict_host_key {
            out.push(String::from("-o"));
            out.push(String::from("StrictHostKeyChecking=ask"));
        }
        out.join(" ")
    } else {
        filtered.push(String::from("-o"));
        filtered.push(String::from("BatchMode=no"));
        if !has_strict_host_key {
            filtered.push(String::from("-o"));
            filtered.push(String::from("StrictHostKeyChecking=ask"));
        }
        filtered.join(" ")
    }
}

fn is_leading_ssh_binary(token: &str) -> bool {
    if token.starts_with(['\'', '"']) {
        return false;
    }
    token == "ssh" || token.ends_with("/ssh")
}

fn is_batch_mode_option(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("batchmode=") || lower.starts_with("batchmode ")
}

fn is_strict_host_key_option(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("stricthostkeychecking=") || lower.starts_with("stricthostkeychecking ")
}

fn strip_outer_quotes(token: &str) -> &str {
    if token.len() >= 2
        && ((token.starts_with('\'') && token.ends_with('\''))
            || (token.starts_with('"') && token.ends_with('"')))
    {
        &token[1..token.len() - 1]
    } else {
        token
    }
}

fn split_shell_preserving_quotes(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }

    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}
