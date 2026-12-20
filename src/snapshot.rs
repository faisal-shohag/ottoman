//! Turns Chrome's accessibility tree into compact `[ref] role "name" flags` lines the model can act on.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use crate::cdp::Browser;

const INTERACTIVE: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "combobox",
    "listbox",
    "option",
    "checkbox",
    "radio",
    "switch",
    "slider",
    "spinbutton",
    "tab",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "treeitem",
    "textField",
    "PopUpButton",
    "ColorWell",
    "DisclosureTriangle",
    "Date",
    "DateTime",
    "InputTime",
];
// Named regions are landmarks like "Messages panel" that the model can scroll inside.
const CONTEXT: &[&str] = &["heading", "StaticText", "image", "dialog", "alertdialog", "alert", "status", "Iframe", "img", "region"];
// Menus and dialogs usually mount at the end of <body>; on long pages they would fall past the line cap.
const LAYERS: &[&str] = &["menu", "listbox", "dialog", "alertdialog"];
const LAYER_LINES: usize = 100;
const FLAGS: &[&str] = &["checked", "selected", "expanded", "disabled", "required", "invalid", "focused", "readonly", "multiselectable"];

/// Ref number → backend DOM node id.
pub type Refs = BTreeMap<usize, i64>;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() > n { s.chars().take(n - 1).collect::<String>() + "…" } else { s.to_string() }
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

struct Walk<'a> {
    by_id: HashMap<&'a str, &'a Value>,
    refs: &'a mut Refs,
    passwords: &'a HashSet<i64>,
    lines: Vec<String>,
    dropped: usize,
    limit: usize,
    seen: HashSet<&'a str>,
    layer_pass: bool,
}

impl<'a> Walk<'a> {
    fn editable(n: Option<&Value>) -> bool {
        n.and_then(|n| n["properties"].as_array())
            .is_some_and(|ps| ps.iter().any(|p| p["name"] == "editable" && !p["value"]["value"].is_null() && p["value"]["value"] != false))
    }

    fn visit(&mut self, n: &'a Value, inside_interactive: bool) {
        let id = n["nodeId"].as_str().unwrap_or("");
        if self.seen.contains(id) {
            return;
        }
        if self.layer_pass {
            self.seen.insert(id);
        }
        // A contenteditable without a role shows up as generic; list its root as a textbox.
        let parent = n["parentId"].as_str().and_then(|p| self.by_id.get(p).copied());
        let raw_role = text(&n["role"]["value"]);
        let editable_root = Self::editable(Some(n)) && !Self::editable(parent);
        let role = if editable_root && !INTERACTIVE.contains(&raw_role.as_str()) { "textbox".to_string() } else { raw_role };
        let name = text(&n["name"]["value"]).trim().to_string();
        let ignored = n["ignored"].as_bool().unwrap_or(false);
        let interactive = !ignored && INTERACTIVE.contains(&role.as_str());
        let backend = n["backendDOMNodeId"].as_i64();
        let show = !ignored
            && backend.is_some()
            && (interactive || (CONTEXT.contains(&role.as_str()) && !name.is_empty() && !(inside_interactive && role == "StaticText")));
        if show {
            if self.lines.len() >= self.limit {
                self.dropped += 1;
            } else {
                let r = self.refs.len() + 1;
                let backend = backend.unwrap_or_default();
                self.refs.insert(r, backend);
                let mut line = if role == "StaticText" {
                    format!("[{r}] text \"{}\"", clip(&name, 160))
                } else if name.is_empty() {
                    format!("[{r}] {role}")
                } else {
                    format!("[{r}] {role} \"{}\"", clip(&name, 100))
                };
                if self.passwords.contains(&backend) {
                    // Never shown or typed into; the user fills passwords themselves.
                    line += " password (blocked)";
                } else {
                    let value = text(&n["value"]["value"]);
                    if !value.is_empty() && value != name {
                        line += &format!(" value=\"{}\"", clip(&value, 100));
                    }
                }
                for p in n["properties"].as_array().into_iter().flatten() {
                    let pname = p["name"].as_str().unwrap_or("");
                    let v = &p["value"]["value"];
                    if pname == "level" && role == "heading" {
                        line += &format!(" h{}", text(v));
                    } else if FLAGS.contains(&pname) && !v.is_null() && *v != false && *v != "false" && *v != "" && *v != 0 {
                        line += &if *v == "mixed" { format!(" {pname}=mixed") } else { format!(" {pname}") };
                    }
                }
                self.lines.push(line);
            }
        }
        for c in n["childIds"].as_array().into_iter().flatten() {
            if let Some(child) = c.as_str().and_then(|c| self.by_id.get(c).copied()) {
                self.visit(child, inside_interactive || interactive);
            }
        }
    }
}

/// Formats AX nodes as lines like `[3] button "Send" disabled`. Text under an interactive node is skipped because
/// the node's name already carries it. Every line gets a ref, so plain text (a clickable div) can be clicked too.
/// Open menus and dialogs are listed first and do not count against `max_lines`.
pub fn format_tree(nodes: &[Value], refs: &mut Refs, max_lines: usize, passwords: &HashSet<i64>) -> Vec<String> {
    let by_id: HashMap<&str, &Value> = nodes.iter().filter_map(|n| Some((n["nodeId"].as_str()?, n))).collect();
    let root = nodes.iter().find(|n| n["parentId"].is_null()).or(nodes.first());
    let mut w = Walk { by_id, refs, passwords, lines: vec![], dropped: 0, limit: max_lines, seen: HashSet::new(), layer_pass: false };
    let layers: Vec<&Value> = nodes
        .iter()
        .filter(|n| {
            !n["ignored"].as_bool().unwrap_or(false)
                && LAYERS.contains(&text(&n["role"]["value"]).as_str())
                && n["childIds"].as_array().is_some_and(|c| !c.is_empty())
        })
        .collect();
    if !layers.is_empty() {
        w.layer_pass = true;
        w.lines.push("Open menu/dialog:".into());
        for l in layers {
            w.limit = w.lines.len() + LAYER_LINES;
            w.visit(l, false);
        }
        if w.lines.len() == 1 {
            w.lines.pop(); // only empty layers
        }
        w.layer_pass = false;
        w.dropped = 0;
        if !w.lines.is_empty() {
            w.lines.push("Page:".into());
        }
    }
    w.limit = w.lines.len() + max_lines;
    if let Some(root) = root {
        w.visit(root, false);
    }
    if w.dropped > 0 {
        w.lines.push(format!("… {} more elements not shown. Scroll, or use read for text.", w.dropped));
    }
    w.lines
}

/// What changed between two views of the same surface, for the planner: lines added and removed after ignoring
/// renumbered `[ref]` prefixes and whitespace. None when nothing meaningful changed or either side is empty.
/// Bounded to `max` lines per side. Reference data only; the current view is authoritative.
pub fn changed(prev: &str, cur: &str, max: usize) -> Option<String> {
    if max == 0 || prev.is_empty() || cur.is_empty() {
        return None;
    }
    fn norm(line: &str) -> String {
        let l = line.trim();
        let l = if l.starts_with('[') && l.contains(']') { l.split_once(']').map(|(_, r)| r.trim()).unwrap_or(l) } else { l };
        l.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    let a: Vec<String> = prev.lines().map(norm).filter(|l| !l.is_empty()).collect();
    let b: Vec<String> = cur.lines().map(norm).filter(|l| !l.is_empty()).collect();
    let removed: Vec<&String> = a.iter().filter(|l| !b.contains(l)).take(max).collect();
    let added: Vec<&String> = b.iter().filter(|l| !a.contains(l)).take(max).collect();
    if removed.is_empty() && added.is_empty() {
        return None;
    }
    let mut out = String::from("What changed since the last view (reference only; the current view below is authoritative):");
    for l in removed {
        out.push_str(&format!("\n- {l}"));
    }
    for l in added {
        out.push_str(&format!("\n+ {l}"));
    }
    Some(out)
}

/// Backend node ids of password inputs in the main document, so the snapshot marks them blocked.
async fn password_inputs(b: &Browser) -> HashSet<i64> {
    let mut out = HashSet::new();
    let Ok(doc) = b.send("DOM.getDocument", json!({ "depth": 0 })).await else { return out };
    let Ok(r) = b.send("DOM.querySelectorAll", json!({ "nodeId": doc["root"]["nodeId"], "selector": "input[type=password]" })).await else { return out };
    for id in r["nodeIds"].as_array().into_iter().flatten() {
        if let Ok(d) = b.send("DOM.describeNode", json!({ "nodeId": id })).await
            && let Some(bid) = d["node"]["backendNodeId"].as_i64()
        {
            out.insert(bid);
        }
    }
    out
}

/// Snapshot of the active tab, including same-process iframes. Shadow DOM is already part of the AX tree.
pub async fn snapshot(b: &Browser, max_lines: usize) -> Result<(String, Refs), String> {
    let mut refs = Refs::new();
    let frames = b.send("Page.getFrameTree", json!({})).await?;
    let info_expr = json!({ "expression": "JSON.stringify([document.title, location.href, scrollY, document.documentElement.scrollHeight, innerHeight])", "returnByValue": true });
    let (r, passwords, nodes) = tokio::try_join!(
        b.send("Runtime.evaluate", info_expr),
        async { Ok::<_, String>(password_inputs(b).await) },
        b.send("Accessibility.getFullAXTree", json!({})),
    )?;
    let info: Value = serde_json::from_str(r["result"]["value"].as_str().unwrap_or("[]")).unwrap_or_default();
    let (title, url) = (text(&info[0]), text(&info[1]));
    let (scroll, height, viewport) = (info[2].as_f64().unwrap_or(0.0), info[3].as_f64().unwrap_or(0.0), info[4].as_f64().unwrap_or(0.0));
    let mut lines = vec![format!("Page: \"{title}\" {url}"), format!("Scroll: {} of {}px", scroll.round(), (height - viewport).max(0.0).round())];
    lines.extend(format_tree(nodes["nodes"].as_array().map(Vec::as_slice).unwrap_or(&[]), &mut refs, max_lines, &passwords));

    // shortcut: cross-origin (out-of-process) iframes are skipped; they need their own target session.
    let mut queue: Vec<Value> = frames["frameTree"]["childFrames"].as_array().cloned().unwrap_or_default();
    while !queue.is_empty() {
        let f = queue.remove(0);
        queue.extend(f["childFrames"].as_array().cloned().unwrap_or_default());
        if let Ok(sub) = b.send("Accessibility.getFullAXTree", json!({ "frameId": f["frame"]["id"] })).await {
            let budget = max_lines.saturating_sub(lines.len()).max(20);
            let sub_lines = format_tree(sub["nodes"].as_array().map(Vec::as_slice).unwrap_or(&[]), &mut refs, budget, &passwords);
            if !sub_lines.is_empty() {
                let name = f["frame"]["name"].as_str().filter(|s| !s.is_empty()).or(f["frame"]["url"].as_str()).unwrap_or("");
                lines.push(format!("--- inside iframe {name} ---"));
                lines.extend(sub_lines);
                lines.push("--- end iframe ---".into());
            }
        }
    }
    if let Some(d) = b.dialog() {
        lines.push(format!("!! A {} dialog is open: \"{}\". Use dialog accept or dialog dismiss.", d.kind, d.message));
    }
    Ok((lines.join("\n"), refs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, name: &str, extra: Value) -> Value {
        let mut n = json!({ "nodeId": id, "role": { "value": role }, "name": { "value": name }, "backendDOMNodeId": id.parse::<i64>().unwrap() * 10 });
        for (k, v) in extra.as_object().unwrap() {
            n[k] = v.clone();
        }
        n
    }

    fn tree() -> Vec<Value> {
        vec![
            node("1", "RootWebArea", "Shop", json!({ "childIds": ["2", "3", "6", "8", "9", "11"] })),
            node("2", "heading", "Products", json!({ "parentId": "1", "properties": [{ "name": "level", "value": { "value": 1 } }] })),
            node(
                "3",
                "button",
                "Add to cart",
                json!({ "parentId": "1", "childIds": ["4"], "properties": [{ "name": "disabled", "value": { "value": true } }] }),
            ),
            node("4", "StaticText", "Add to cart", json!({ "parentId": "3", "childIds": ["5"] })),
            node("5", "InlineTextBox", "Add to cart", json!({ "parentId": "4" })),
            node("6", "generic", "", json!({ "parentId": "1", "ignored": true, "childIds": ["7"] })),
            node(
                "7",
                "textbox",
                "Email",
                json!({ "parentId": "6", "value": { "value": "a@b.co" }, "properties": [{ "name": "required", "value": { "value": true } }, { "name": "focused", "value": { "value": false } }] }),
            ),
            node("8", "checkbox", "Terms", json!({ "parentId": "1", "properties": [{ "name": "checked", "value": { "value": "mixed" } }] })),
            node("9", "generic", "", json!({ "parentId": "1", "childIds": ["10"] })),
            node("10", "StaticText", "Download report", json!({ "parentId": "9" })),
            node("11", "StaticText", "", json!({ "parentId": "1" })),
        ]
    }

    #[test]
    fn lists_interactive_and_text_nodes() {
        let mut refs = Refs::new();
        assert_eq!(
            format_tree(&tree(), &mut refs, 100, &HashSet::new()),
            vec![
                "[1] heading \"Products\" h1",
                "[2] button \"Add to cart\" disabled",
                "[3] textbox \"Email\" value=\"a@b.co\" required",
                "[4] checkbox \"Terms\" checked=mixed",
                "[5] text \"Download report\""
            ]
        );
        assert_eq!(refs.into_iter().collect::<Vec<_>>(), vec![(1, 20), (2, 30), (3, 70), (4, 80), (5, 100)]);
    }

    #[test]
    fn marks_password_fields_blocked_without_value() {
        let mut refs = Refs::new();
        let lines = format_tree(&tree(), &mut refs, 100, &HashSet::from([70]));
        assert_eq!(lines[2], "[3] textbox \"Email\" password (blocked) required");
    }

    #[test]
    fn caps_lines() {
        let mut refs = Refs::new();
        let lines = format_tree(&tree(), &mut refs, 2, &HashSet::new());
        assert_eq!(lines.len(), 3);
        assert!(lines[2].starts_with("… 3 more elements"));
        assert_eq!(refs.len(), 2);
    }

    #[test]
    fn contenteditable_root_is_a_textbox() {
        let ed = json!([{ "name": "editable", "value": { "value": "richtext" } }]);
        let nodes = vec![
            node("1", "RootWebArea", "", json!({ "childIds": ["2"] })),
            node("2", "generic", "Notes", json!({ "parentId": "1", "childIds": ["3"], "properties": ed })),
            node("3", "StaticText", "hello", json!({ "parentId": "2", "properties": ed })),
        ];
        assert_eq!(format_tree(&nodes, &mut Refs::new(), 10, &HashSet::new()), vec!["[1] textbox \"Notes\""]);
    }

    #[test]
    fn open_menu_first() {
        let mut nodes = vec![];
        let ids: Vec<String> = (2..12).map(|i| i.to_string()).collect();
        let mut root_children: Vec<Value> = ids.iter().map(|i| json!(i)).collect();
        root_children.push(json!("20"));
        nodes.push(node("1", "RootWebArea", "", json!({ "childIds": root_children })));
        for (i, id) in ids.iter().enumerate() {
            nodes.push(node(id, "button", &format!("Post {i}"), json!({ "parentId": "1" })));
        }
        nodes.push(node("20", "menu", "", json!({ "parentId": "1", "childIds": ["21"] })));
        nodes.push(node("21", "menuitemradio", "New posts", json!({ "parentId": "20" })));
        let mut refs = Refs::new();
        let lines = format_tree(&nodes, &mut refs, 3, &HashSet::new());
        assert_eq!(&lines[..3], &["Open menu/dialog:", "[1] menuitemradio \"New posts\"", "Page:"]);
        assert_eq!(lines.iter().filter(|l| l.contains("New posts")).count(), 1);
        assert!(lines.last().unwrap().starts_with("… 7 more elements"));
        assert_eq!(refs[&1], 210);
    }

    #[test]
    fn continues_numbering() {
        let mut refs = Refs::from([(1, 999)]);
        assert_eq!(format_tree(&[node("1", "link", "Home", json!({}))], &mut refs, 10, &HashSet::new()), vec!["[2] link \"Home\""]);
    }

    #[test]
    fn diff_ignores_ref_numbers_and_reports_changes() {
        let a = "[1] button \"Send\"\n[2] textbox \"Email\" value=\"a@b.co\"";
        let b = "[7] button \"Send\"\n[8] textbox \"Email\" value=\"wrong@b.co\"\n[9] text \"Message sent\"";
        let d = changed(a, b, 10).unwrap();
        assert!(d.contains("- textbox \"Email\" value=\"a@b.co\""), "{d}");
        assert!(d.contains("+ textbox \"Email\" value=\"wrong@b.co\""), "{d}");
        assert!(d.contains("+ text \"Message sent\""), "{d}");
        assert!(!d.contains("\"Send\""), "{d}");
        assert!(changed(a, a, 10).is_none());
        assert!(changed(a, "", 10).is_none());
        assert!(changed("", a, 10).is_none());
        let many: String = (0..20).map(|i| format!("line {i}\n")).collect();
        assert!(changed("", &many, 5).is_none());
        assert_eq!(changed("line 0", &many, 3).unwrap().lines().count(), 4);
    }
}
