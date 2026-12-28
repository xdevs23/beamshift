// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cdp::PageSession;
use crate::error::{HarnessError, HarnessResult};
use crate::receipt::MeasurementRecord;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LayoutBox {
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    pub fn is_positive(self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }
}

pub async fn box_of(page: &PageSession, selector: &str) -> HarnessResult<LayoutBox> {
    let sel_json = serde_json::to_string(selector)
        .map_err(|err| HarnessError::json("encode selector", err))?;
    let script = format!(
        r"(() => {{
            const els = Array.from(document.querySelectorAll({sel_json}));
            if (els.length !== 1) return {{ ok: false, count: els.length }};
            const r = els[0].getBoundingClientRect();
            return {{ ok: true, box: {{ x: r.x, y: r.y, width: r.width, height: r.height }} }};
        }})()"
    );
    let val = page.eval_json(&script).await?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(HarnessError::assertion(format!(
            "box_of({selector:?}) expected exactly 1 element, got {val}"
        )));
    }
    let rect: LayoutBox = serde_json::from_value(val.get("box").cloned().unwrap_or(Value::Null))
        .map_err(|err| HarnessError::json("decode LayoutBox", err))?;
    if !rect.is_positive() {
        return Err(HarnessError::assertion(format!(
            "box_of({selector:?}) returned collapsed box ({}x{})",
            rect.width, rect.height
        )));
    }
    Ok(rect)
}

pub async fn boxes_of(page: &PageSession, selector: &str) -> HarnessResult<Vec<LayoutBox>> {
    let sel_json = serde_json::to_string(selector)
        .map_err(|err| HarnessError::json("encode selector", err))?;
    let script = format!(
        r"(() => {{
            return Array.from(document.querySelectorAll({sel_json})).map(el => {{
                const r = el.getBoundingClientRect();
                return {{ x: r.x, y: r.y, width: r.width, height: r.height }};
            }});
        }})()"
    );
    let val = page.eval_json(&script).await?;
    let rects: Vec<LayoutBox> =
        serde_json::from_value(val).map_err(|err| HarnessError::json("decode boxes_of", err))?;
    if rects.is_empty() {
        return Err(HarnessError::assertion(format!(
            "boxes_of({selector:?}) matched zero elements"
        )));
    }
    Ok(rects)
}

pub fn check_inside(
    predicate: impl Into<String>,
    child: LayoutBox,
    parent: LayoutBox,
    tol: f64,
) -> MeasurementRecord {
    let passed = child.is_positive()
        && parent.is_positive()
        && child.x >= parent.x - tol
        && child.y >= parent.y - tol
        && child.right() <= parent.right() + tol
        && child.bottom() <= parent.bottom() + tol;
    MeasurementRecord {
        predicate: predicate.into(),
        passed,
        actual: json!({ "child": child, "parent": parent, "tol": tol }),
        diagnostic: false,
    }
}

pub fn check_no_overlap(
    predicate: impl Into<String>,
    boxes: &[LayoutBox],
    tol: f64,
) -> MeasurementRecord {
    let mut overlaps = Vec::new();
    let all_positive = !boxes.is_empty() && boxes.iter().all(|b| b.is_positive());
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let a = boxes[i];
            let b = boxes[j];
            let horiz = a.x < b.right() - tol && b.x < a.right() - tol;
            let vert = a.y < b.bottom() - tol && b.y < a.bottom() - tol;
            if horiz && vert {
                overlaps.push(json!({ "i": i, "j": j, "a": a, "b": b }));
            }
        }
    }
    MeasurementRecord {
        predicate: predicate.into(),
        passed: all_positive && overlaps.is_empty(),
        actual: json!({ "count": boxes.len(), "overlaps": overlaps }),
        diagnostic: false,
    }
}

pub async fn check_no_horizontal_clipping(
    page: &PageSession,
    predicate: impl Into<String>,
    selector: &str,
) -> HarnessResult<MeasurementRecord> {
    let sel_json = serde_json::to_string(selector)
        .map_err(|err| HarnessError::json("encode selector", err))?;
    let script = format!(
        r"(() => {{
            const nodes = Array.from(document.querySelectorAll({sel_json}));
            const clipped = [];
            for (const el of nodes) {{
                const cs = getComputedStyle(el);
                if (cs.overflowX !== 'visible' && el.clientWidth > 0 && el.scrollWidth > el.clientWidth + 1) {{
                    clipped.push({{
                        tag: el.tagName.toLowerCase(),
                        text: (el.textContent || '').trim().slice(0, 40),
                        clientWidth: el.clientWidth,
                        scrollWidth: el.scrollWidth,
                    }});
                }}
            }}
            return {{ checked: nodes.length, clipped }};
        }})()"
    );
    let val = page.eval_json(&script).await?;
    let checked = val.get("checked").and_then(Value::as_u64).ok_or_else(|| {
        HarnessError::assertion(format!(
            "check_no_horizontal_clipping({selector:?}) missing checked count"
        ))
    })?;
    let clipped_len = val
        .get("clipped")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HarnessError::assertion(format!(
                "check_no_horizontal_clipping({selector:?}) missing clipped array"
            ))
        })?
        .len();
    Ok(MeasurementRecord {
        predicate: predicate.into(),
        passed: checked > 0 && clipped_len == 0,
        actual: val,
        diagnostic: false,
    })
}
