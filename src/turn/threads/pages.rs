//! Last resort when even the recent tool results do not fit. Work on the
//! provider's view only. Never rerun a command to recover omitted output.

use serde_json::Value;

use super::{FOLDED, call_of, char_weight, role, value_weight};
use crate::tools::read_lines;

// In the same units as value_weight (four per estimated token). Keep
// enough for a useful excerpt and a page marker, even on repeated refusals.
const MIN_PAGE: u64 = 192;
const OMITTED: &str = "\n[Middle omitted to fit the context window.]\n";

pub(in crate::turn) fn page_tools(messages: &mut [Value], excess_tokens: u64, rejected: bool) -> bool {
    if excess_tokens == 0 && !rejected {
        return false;
    }
    let mut pages = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        if role(message) != "tool" {
            continue;
        }
        let Some(content) = message["content"].as_str() else { continue };
        if content.len() < MIN_PAGE as usize / 4 || content.starts_with(FOLDED) {
            continue;
        }
        let weight = value_weight(&message["content"]);
        if weight <= MIN_PAGE {
            continue;
        }
        let name = call_of(messages, i).and_then(|c| c["function"]["name"].as_str());
        if name != Some("update_plan") {
            pages.push((weight, i, name == Some("read")));
        }
    }
    // Short answers keep their full share. Divide the remainder among the
    // large ones, independent of the order in which the model requested them.
    pages.sort_unstable();
    let total: u64 = pages.iter().map(|p| p.0).sum();
    let mut room = total.saturating_sub(excess_tokens.saturating_mul(4));
    if rejected {
        // Token estimates can be low. Make definite progress on a server refusal.
        room = room.min(total / 2);
    }
    let mut changed = false;
    let mut left = pages.len() as u64;
    for (weight, index, read) in pages {
        let limit = (room / left).max(MIN_PAGE);
        left -= 1;
        let mut used = weight;
        if weight > limit
            && let Some(text) = messages[index]["content"].as_str()
        {
            let page = if read { read_page(text, limit) } else { None }.unwrap_or_else(|| excerpt(text, limit));
            let page = Value::String(page);
            used = value_weight(&page);
            if used < weight {
                messages[index]["content"] = page;
                changed = true;
            }
        }
        room = room.saturating_sub(used);
    }
    changed
}

/// Return a byte index on a character boundary, even on mixed CJK/ASCII lines.
fn bytes(chars: impl Iterator<Item = char>, mut room: u64) -> usize {
    chars
        .map_while(|c| {
            room = room.checked_sub(char_weight(c))?;
            Some(c.len_utf8())
        })
        .sum()
}

fn excerpt(text: &str, limit: u64) -> String {
    // Preserve trailing exit status or diagnostics as well as the start.
    let half = (limit - OMITTED.len() as u64) / 2;
    let head = bytes(text.chars(), half);
    let tail = text.len() - bytes(text.chars().rev(), half);
    format!("{}{OMITTED}{}", &text[..head], &text[tail..])
}

fn read_page(text: &str, limit: u64) -> Option<String> {
    let (first, _) = read_lines(text).next()?;
    let head = &text[..bytes(text.chars(), limit - 80)];
    let Some((rows, _)) = head.rsplit_once('\n') else {
        return Some(format!("{head}…\n[Partial line {first}. Read offset={first} separately.]"));
    };
    let (last, _) = read_lines(rows).last()?;
    Some(format!("{rows}\n[Page ends at line {last}. Next offset={} if needed.]", last.saturating_add(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_refusals_keep_small_results_and_exit_codes_and_eventually_stop() {
        let shell = format!("build started\n{}\n[exit code 1 · 2.0s]", "行".repeat(5000));
        let mut messages = [
            json!({"role":"tool","tool_call_id":"a","content":"short"}),
            json!({"role":"tool","tool_call_id":"b","content":shell}),
        ];
        for _ in 0..12 {
            if !page_tools(&mut messages, 0, true) {
                break;
            }
        }
        assert!(!page_tools(&mut messages, 0, true));
        assert_eq!(messages[0]["content"], "short");
        let output = messages[1]["content"].as_str().unwrap();
        assert!(output.starts_with("build started") && output.ends_with("[exit code 1 · 2.0s]"));
        assert!(output.contains(OMITTED));
    }

    #[test]
    fn a_partial_line_never_advances_past_unseen_text() {
        let page = read_page(&format!("42: {}\n43: end", "行".repeat(200)), MIN_PAGE).unwrap();
        assert!(page.contains("Partial line 42") && page.contains("offset=42"));
        assert!(value_weight(&Value::String(page)) <= MIN_PAGE);
    }
}
