// SPDX-License-Identifier: AGPL-3.0-only

use super::types::DraftRenderError;

pub(super) const WEBRTC_LOCKDOWN_AND_CHROME_SCRIPT: &str = r"(function() {
  for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'mozRTCPeerConnection', 'RTCDataChannel']) {
    try {
      Object.defineProperty(globalThis, name, {
        value: undefined,
        writable: false,
        configurable: false,
      });
    } catch (_) {
      try { delete globalThis[name]; } catch (_) {}
    }
  }
  const apply = () => {
    const parent = document.head || document.documentElement;
    if (!parent || document.getElementById('__beamshift-draft-capture-style')) return;
    const style = document.createElement('style');
    style.id = '__beamshift-draft-capture-style';
    style.textContent = '[data-draft-chrome] { display: none !important; visibility: hidden !important; } *, *::before, *::after { caret-color: transparent !important; }';
    parent.appendChild(style);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', apply, { once: true });
  } else {
    apply();
  }
})();";

pub(super) const MOBILE_VIEWPORT_FALLBACK_SCRIPT: &str = r#"(function() {
  const ensureViewport = () => {
    if (document.querySelector('meta[name="viewport" i]')) return;
    const parent = document.head || document.documentElement;
    if (!parent) return;
    const meta = document.createElement('meta');
    meta.name = 'viewport';
    meta.content = 'width=device-width, initial-scale=1';
    parent.appendChild(meta);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', ensureViewport, { once: true });
  } else {
    ensureViewport();
  }
})();"#;

pub(super) fn apply_state_js_expression(state_name: &str) -> Result<String, DraftRenderError> {
    let encoded = serde_json::to_string(state_name).map_err(DraftRenderError::Json)?;
    Ok(format!(
        r"(async () => {{
            const targetState = {encoded};
            const hook = window.__beamshiftDraft;
            if (hook && typeof hook.setState === 'function') {{
                await hook.setState(targetState);
            }} else {{
                document.documentElement.setAttribute('data-draft-state', targetState);
                window.dispatchEvent(new CustomEvent('beamshift:draft-state', {{ detail: {{ state: targetState }} }}));
            }}
            return true;
        }})()"
    ))
}

#[must_use]
pub(super) fn ready_and_measure_js_expression(viewport_h: u32, is_mobile: bool) -> String {
    let mobile_viewport_js = if is_mobile {
        r#"if (!document.querySelector('meta[name="viewport" i]')) {
                const vpParent = document.head || document.documentElement;
                if (vpParent) {
                    const meta = document.createElement('meta');
                    meta.name = 'viewport';
                    meta.content = 'width=device-width, initial-scale=1';
                    vpParent.appendChild(meta);
                }
            }"#
    } else {
        ""
    };
    format!(
        r"(async () => {{
            const parent = document.head || document.documentElement;
            if (parent && !document.getElementById('__beamshift-draft-capture-style')) {{
                const style = document.createElement('style');
                style.id = '__beamshift-draft-capture-style';
                style.textContent = '[data-draft-chrome] {{ display: none !important; visibility: hidden !important; }} *, *::before, *::after {{ caret-color: transparent !important; }}';
                parent.appendChild(style);
            }}
            {mobile_viewport_js}
            if (document.fonts && document.fonts.ready) await document.fonts.ready;
            await Promise.all(Array.from(document.querySelectorAll('img')).map((img) => img.complete ? Promise.resolve() : new Promise((r) => {{
                img.addEventListener('load', () => r(), {{ once: true }});
                img.addEventListener('error', () => r(), {{ once: true }});
            }})));
            await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
            const h = Math.max({viewport_h}, document.documentElement ? document.documentElement.scrollHeight : 0, document.body ? document.body.scrollHeight : 0);
            return Math.ceil(h);
        }})()"
    )
}
