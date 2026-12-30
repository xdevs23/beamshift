// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{ViolationKind, find_violations};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFixtureDir {
    path: PathBuf,
}

impl TempFixtureDir {
    fn create(label: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "beamshift-css-hygiene-{label}-{}-{id}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(path.join("src"))?;
        Ok(Self { path })
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), Box<dyn Error>> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, content)?;
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFixtureDir {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(error) = fs::remove_dir_all(&self.path)
        {
            eprintln!("failed to clean up {}: {error}", self.path.display());
        }
    }
}

#[test]
fn accepts_minimal_tokens_keyframes_and_allowed_primitives() -> Result<(), Box<dyn Error>> {
    let fixture = TempFixtureDir::create("clean")?;
    fixture.write(
        "style.css",
        r#"@import "tailwindcss";
@font-face {
  font-family: "Mona Sans";
  src: url("/assets/fonts/MonaSans.woff2") format("woff2");
}
:root {
  --canvas: light-dark(oklch(96.7% 0 0), oklch(0% 0 0));
}
@theme {
  --color-canvas: var(--canvas);
  @keyframes rise {
    from { opacity: 0.5; }
  }
}
@layer base {
  body[data-dragging-project] { cursor: grabbing; }
}
@layer components {
  .bs-rim-card { opacity: 0.28; }
  :is(.bs-rim-row, .bs-rim-left, .bs-rim-hover)[data-file="a.b"]::before { content: ""; }
  .bs-shimmer-live { color: transparent; }
  .css-spinner { @apply inline-block rounded-full; }
}
"#,
    )?;
    fixture.write(
        "src/lib.rs",
        r#"struct Theme { dark: bool }
fn render() -> &'static str {
    let theme = Theme { dark: true };
    if theme.dark {
        "flex bg-canvas text-text"
    } else {
        "flex bg-surface text-text"
    }
}
"#,
    )?;
    fixture.write("index.html", r#"<body class="bg-canvas text-text"></body>"#)?;

    let violations = find_violations(fixture.path())?;
    assert!(
        violations.is_empty(),
        "unexpected violations: {violations:?}"
    );
    Ok(())
}

#[test]
fn rejects_css_exceeding_line_ceiling_across_multiple_files() -> Result<(), Box<dyn Error>> {
    let fixture = TempFixtureDir::create("line-limit")?;
    let mut main_css = String::from(":root {\n");
    for i in 0..480 {
        writeln!(main_css, "  --t-{i}: oklch(50% 0 0);")?;
    }
    main_css.push_str("}\n");
    fixture.write("style.css", &main_css)?;

    let mut extra_css = String::from(":root {\n");
    for i in 0..25 {
        writeln!(extra_css, "  --extra-{i}: oklch(40% 0 0);")?;
    }
    extra_css.push_str("}\n");
    fixture.write("styles/extra.css", &extra_css)?;

    let violations = find_violations(fixture.path())?;
    assert_eq!(violations.len(), 1);
    assert_eq!(
        violations[0].kind,
        ViolationKind::CssLineLimitExceeded {
            total_lines: 509,
            limit: 500,
        }
    );
    Ok(())
}

#[test]
fn rejects_disallowed_raw_css_classes_including_nested_and_is_selectors()
-> Result<(), Box<dyn Error>> {
    let fixture = TempFixtureDir::create("disallowed-class")?;
    fixture.write(
        "style.css",
        r"@layer components {
  .board-task-card { padding: 8px; }
  :is(.bs-rim-card, .custom-panel):hover { opacity: 1; }
  .bs-rim-card {
    .nested-feature-box { display: flex; }
  }
}
@media (max-width: 767px) {
  .mobile-override { display: none; }
}
@utility custom-utility {
  padding: 4px;
}
@scope (.scoped-panel) to (.scoped-inner) {
  p { margin: 0; }
}
.\66 oo { color: red; }
.bs-rim-custom { opacity: 0.5; }
",
    )?;

    let violations = find_violations(fixture.path())?;
    let names: Vec<&str> = violations
        .iter()
        .filter_map(|v| match &v.kind {
            ViolationKind::DisallowedCssClass { class_name } => Some(class_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "board-task-card",
            "custom-panel",
            "nested-feature-box",
            "mobile-override",
            "custom-utility",
            "scoped-panel",
            "scoped-inner",
            "foo",
            "bs-rim-custom",
        ]
    );
    Ok(())
}

#[test]
fn rejects_dark_tailwind_variants_in_rust_html_and_apply() -> Result<(), Box<dyn Error>> {
    let fixture = TempFixtureDir::create("dark-variant")?;
    fixture.write(
        "style.css",
        "@layer components {
  .bs-rim-card {
    @apply bg-surface dark:bg-canvas;
    @variant dark {
      opacity: 0.5;
    }
  }
}
",
    )?;
    fixture.write(
        "src/view.rs",
        r##"struct State { dark: bool }
fn view() -> (&'static str, &'static str) {
    let state = State { dark: false };
    let a = if state.dark { "px-2 dark:text-white hover:dark:bg-surface not-dark:bg-white" } else { "px-2" };
    let b = r#"dark:[color:red] dark:*:text-text dark:**:text-muted"#;
    (a, b)
}
"##,
    )?;
    fixture.write(
        "index.html",
        r#"<!-- dark:bg-black --><body class="dark:bg-black"></body>"#,
    )?;

    let violations = find_violations(fixture.path())?;
    let tokens: Vec<&str> = violations
        .iter()
        .filter_map(|v| match &v.kind {
            ViolationKind::DarkTailwindVariant { token } => Some(token.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tokens,
        vec![
            "dark:bg-black",
            "dark:text-white",
            "dark:bg-surface",
            "not-dark:bg-white",
            "dark:[color:red]",
            "dark:*:text-text",
            "dark:**:text-muted",
            "dark:bg-canvas",
            "@variant dark",
        ]
    );
    Ok(())
}
