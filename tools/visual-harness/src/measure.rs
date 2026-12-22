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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitPointResult {
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub tag: Option<String>,
    pub role: Option<String>,
    pub text: Option<String>,
    pub inside_expected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemHitResult {
    pub item_text: String,
    pub all_points_hit: bool,
    pub points: Vec<HitPointResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PopoverCheckDetail {
    pub popover_box: Option<LayoutBox>,
    pub inside_viewport: bool,
    pub clipped_by_ancestor: Option<String>,
    pub item_count: usize,
    pub item_hits: Vec<ItemHitResult>,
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

pub async fn check_popover_visible_and_hittable(
    page: &PageSession,
    predicate: impl Into<String>,
    popover_selector: &str,
    item_selector: &str,
    viewport_width: u32,
    viewport_height: u32,
) -> HarnessResult<MeasurementRecord> {
    let pop_json = serde_json::to_string(popover_selector)
        .map_err(|err| HarnessError::json("encode popover selector", err))?;
    let item_json = serde_json::to_string(item_selector)
        .map_err(|err| HarnessError::json("encode item selector", err))?;

    let script = format!(
        r"(() => {{
            const pop = document.querySelector({pop_json});
            if (!pop) return {{ found: false }};
            const pr = pop.getBoundingClientRect();
            const popover_box = {{ x: pr.x, y: pr.y, width: pr.width, height: pr.height }};
            const inside_viewport = pr.width > 0 && pr.height > 0
                && pr.x >= -1 && pr.y >= -1
                && pr.right <= {viewport_width} + 1
                && pr.bottom <= {viewport_height} + 1;

            const isClipping = (v) => v === 'hidden' || v === 'clip' || v === 'auto' || v === 'scroll';
            let clipped_by_ancestor = null;
            let anc = pop.parentElement;
            while (anc && anc !== document.documentElement) {{
                const cs = getComputedStyle(anc);
                const clipsY = isClipping(cs.overflowY) || isClipping(cs.overflow);
                const clipsX = isClipping(cs.overflowX) || isClipping(cs.overflow);
                if (clipsY || clipsX) {{
                    const ar = anc.getBoundingClientRect();
                    if ((clipsY && (pr.bottom > ar.bottom + 1 || pr.top < ar.top - 1))
                        || (clipsX && (pr.right > ar.right + 1 || pr.left < ar.left - 1))) {{
                        clipped_by_ancestor = anc.tagName.toLowerCase() + '.' + String(anc.className || '').trim().split(/\s+/).join('.')
                            + ' (overflow=' + cs.overflowX + '/' + cs.overflowY
                            + ', ancestor=' + ar.left.toFixed(1) + ',' + ar.top.toFixed(1) + '..' + ar.right.toFixed(1) + ',' + ar.bottom.toFixed(1)
                            + ', popover=' + pr.left.toFixed(1) + ',' + pr.top.toFixed(1) + '..' + pr.right.toFixed(1) + ',' + pr.bottom.toFixed(1) + ')';
                        break;
                    }}
                }}
                anc = anc.parentElement;
            }}

            const items = Array.from(pop.querySelectorAll({item_json}));
            const item_hits = items.map(item => {{
                const ir = item.getBoundingClientRect();
                const dx = Math.min(6, ir.width / 4);
                const dy = Math.min(6, ir.height / 4);
                const probes = [
                    ['center', ir.x + ir.width / 2, ir.y + ir.height / 2],
                    ['top-left', ir.x + dx, ir.y + dy],
                    ['top-right', ir.right - dx, ir.y + dy],
                    ['bottom-left', ir.x + dx, ir.bottom - dy],
                    ['bottom-right', ir.right - dx, ir.bottom - dy],
                ];
                const points = probes.map(([label, px, py]) => {{
                    const hit = document.elementFromPoint(px, py);
                    const inside_expected = !!(hit && (hit === item || item.contains(hit)));
                    return {{
                        label,
                        x: px,
                        y: py,
                        tag: hit ? hit.tagName.toLowerCase() : null,
                        role: hit ? hit.getAttribute('role') : null,
                        text: hit ? (hit.textContent || '').trim().slice(0, 60) : null,
                        inside_expected,
                    }};
                }});
                return {{
                    item_text: (item.textContent || '').trim().slice(0, 60),
                    all_points_hit: points.every(p => p.inside_expected),
                    points,
                }};
            }});

            return {{
                found: true,
                popover_box,
                inside_viewport,
                clipped_by_ancestor,
                item_count: items.length,
                item_hits,
            }};
        }})()"
    );

    let val = page.eval_json(&script).await?;
    let found = val.get("found").and_then(Value::as_bool).unwrap_or(false);
    if !found {
        return Ok(MeasurementRecord {
            predicate: predicate.into(),
            passed: false,
            actual: json!({ "found": false, "popover_selector": popover_selector }),
            diagnostic: false,
        });
    }
    let detail: PopoverCheckDetail = serde_json::from_value(val.clone())
        .map_err(|err| HarnessError::json("decode popover check", err))?;

    let positive = detail.popover_box.is_some_and(LayoutBox::is_positive);
    let not_clipped = detail.clipped_by_ancestor.is_none();
    let all_items_hittable =
        detail.item_count > 0 && detail.item_hits.iter().all(|h| h.all_points_hit);
    let passed = positive && detail.inside_viewport && not_clipped && all_items_hittable;

    Ok(MeasurementRecord {
        predicate: predicate.into(),
        passed,
        actual: val,
        diagnostic: false,
    })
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
