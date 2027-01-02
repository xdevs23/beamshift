// SPDX-License-Identifier: AGPL-3.0-only

const TEXT_PREVIEW_EXTENSIONS: [&str; 47] = [
    "txt", "log", "md", "markdown", "json", "toml", "yaml", "yml", "csv", "tsv", "diff", "patch",
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "css", "scss", "py", "go", "c", "cc", "cpp", "h",
    "hpp", "java", "kt", "nix", "sql", "sh", "bash", "zsh", "lua", "rb", "xml", "ini", "conf",
    "cfg", "env", "svelte", "vue", "graphql", "proto", "lock",
];

#[must_use]
pub fn is_text_preview_file_name(file_name: &str) -> bool {
    file_name.rsplit_once('.').is_some_and(|(_, extension)| {
        TEXT_PREVIEW_EXTENSIONS
            .iter()
            .any(|allowed| extension.eq_ignore_ascii_case(allowed))
    })
}

#[cfg(test)]
mod tests {
    use super::is_text_preview_file_name;

    #[test]
    fn accepts_source_text_and_rejects_active_or_binary_documents() {
        for name in ["README.MD", "lib.rs", "run.log", "feed.xml", ".env"] {
            assert!(is_text_preview_file_name(name), "{name}");
        }
        for name in ["page.html", "logo.svg", "spec.pdf", "app.wasm", "LICENSE"] {
            assert!(!is_text_preview_file_name(name), "{name}");
        }
    }
}
