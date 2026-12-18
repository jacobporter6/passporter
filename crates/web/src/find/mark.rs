//! Marking the found words in the row the page revealed (`[data-target]`),
//! in the extras module: ranges over the row's text nodes, registered as
//! the CSS highlight [`HIGHLIGHT`] (`::highlight(find-match)` in
//! `app.css`). The row's HTML is never changed, so its text stays text
//! (design §8). A browser without the Custom Highlight API shows the row
//! unmarked.

use js_sys::{Array, Function, Reflect};
use protocol::FindWords;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Node, Range};

/// The highlight's name, as `app.css` styles it.
const HIGHLIGHT: &str = "find-match";

/// Marks `words` in the revealed row and scrolls the first mark to the
/// middle of the screen. False when nothing in the row was marked (the
/// row is then left where the page scrolled it).
pub fn show(words: &FindWords) -> bool {
    clear();
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let Ok(Some(row)) = document.query_selector("[data-target]") else {
        return false;
    };
    let ranges = Array::new();
    let mut texts = Vec::new();
    text_nodes(&row, &mut texts);
    for node in texts {
        let text = node.text_content().unwrap_or_default();
        for found in words.ranges(&text) {
            if let Ok(range) = document.create_range()
                && range
                    .set_start(&node, utf16_len(&text[..found.start]))
                    .is_ok()
                && range.set_end(&node, utf16_len(&text[..found.end])).is_ok()
            {
                ranges.push(&range);
            }
        }
    }
    let Some(first) = ranges.get(0).dyn_into::<Range>().ok() else {
        return false;
    };
    register(&ranges);
    if let Some(window) = web_sys::window() {
        let height = window
            .inner_height()
            .ok()
            .and_then(|h| h.as_f64())
            .unwrap_or_default();
        let at = first.get_bounding_client_rect();
        window.scroll_by_with_x_and_y(0.0, at.top() + at.height() / 2.0 - height / 2.0);
    }
    true
}

/// Removes the marks.
pub fn clear() {
    if let Some(registry) = registry() {
        call(&registry, "delete", &[HIGHLIGHT.into()]);
    }
}

/// Registers `ranges` as [`HIGHLIGHT`], where the browser can.
fn register(ranges: &Array) {
    let global = js_sys::global();
    let (Some(registry), Ok(highlight)) = (registry(), Reflect::get(&global, &"Highlight".into()))
    else {
        return;
    };
    let Ok(highlight) = highlight.dyn_into::<Function>() else {
        return;
    };
    if let Ok(marks) = Reflect::construct(&highlight, ranges) {
        call(&registry, "set", &[HIGHLIGHT.into(), marks]);
    }
}

/// `CSS.highlights`, where the browser has it.
fn registry() -> Option<JsValue> {
    let css = Reflect::get(&js_sys::global(), &"CSS".into()).ok()?;
    Reflect::get(&css, &"highlights".into())
        .ok()
        .filter(|r| !r.is_undefined())
}

/// Calls `target.name(args…)`, ignoring failures.
fn call(target: &JsValue, name: &str, args: &[JsValue]) {
    if let Ok(method) = Reflect::get(target, &name.into()).and_then(JsCast::dyn_into::<Function>) {
        let _ = method.apply(target, &args.iter().collect::<Array>());
    }
}

/// The text nodes under `node`, in order, but not a button's label (a
/// row's "Show more").
fn text_nodes(node: &Node, out: &mut Vec<Node>) {
    let mut child = node.first_child();
    while let Some(at) = child {
        match at.node_type() {
            Node::TEXT_NODE => out.push(at.clone()),
            Node::ELEMENT_NODE if at.node_name() != "BUTTON" => text_nodes(&at, out),
            _ => {}
        }
        child = at.next_sibling();
    }
}

/// The length of `text` in UTF-16 code units, which DOM offsets count.
fn utf16_len(text: &str) -> u32 {
    u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::utf16_len;

    #[test]
    fn dom_offsets_count_utf16_units() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("ü"), 1, "two bytes, one unit");
        assert_eq!(utf16_len("🎈"), 2, "four bytes, two units");
    }
}
