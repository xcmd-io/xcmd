//! Properties (Alt+Enter) in the terminal client: the plugin's properties
//! of the marked items (or the one under the cursor) in a form. Editable
//! ones are fields; the rest are listed above them. A field left as it is
//! keeps each item's own value (an empty field: the items differ).
//!
//! As in the window: changes inside folders, and properties the plugin
//! marks with `confirm` (S3's copy onto itself), are asked about once more
//! before they are sent; the rest is sent at once, as a `set_props`
//! operation with progress and questions like any other.

use std::collections::HashMap;

use xcmd_core::props::{self, mode, Merged, Selection};
use xcmd_protocol::{op, Choice, FormField, Kind, ModeChange, ModeOp, PropChange, PropDecl, PropItem, PropType, PropValue, Request};

use super::operations::{Draft, FormTarget};
use super::{App, Form, Pending};

/// The changes of a Properties form, and whether they go inside folders.
pub(super) type Changes = (Vec<(String, PropChange)>, bool);

/// What a Properties form was opened with, and (once checked) what it
/// will change.
#[derive(Clone)]
pub(super) struct PropsDraft {
    /// The editable properties, in the order of their fields.
    pub decls: Vec<PropDecl>,
    /// Each field's text as it was shown.
    pub original: Vec<(String, String)>,
    /// The changes, once checked: sent when the form asking about them is
    /// answered.
    pub changes: Option<Changes>,
}

/// The field holding "change inside folders too".
const INSIDE: &str = "#inside";

fn yes(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "yes" | "y" | "true" | "1" | "on" => Some(true),
        "no" | "n" | "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// A value as a field shows it (and takes it back).
fn field_text(d: &PropDecl, v: &PropValue) -> String {
    match (&d.kind, v) {
        (_, PropValue::Null) => String::new(),
        (PropType::Flag, v) => if v.as_bool() == Some(true) { "yes" } else { "no" }.into(),
        (PropType::DateTime, v) => v.as_f64().map(props::format_local_time).unwrap_or_default(),
        (PropType::Mode, v) => format!("{:o}", v.as_i64().unwrap_or(0) as u32 & 0o7777),
        (_, PropValue::Principal { id, name }) => name.clone().unwrap_or_else(|| id.clone()),
        (_, PropValue::Text(t)) => t.clone(),
        (_, PropValue::Int(i)) => i.to_string(),
        (_, PropValue::Float(f)) => f.to_string(),
        (_, PropValue::Bool(b)) => if *b { "yes" } else { "no" }.into(),
        (_, PropValue::Map(m)) => m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "),
    }
}

/// A value as the list above the fields shows it.
fn shown_text(d: &PropDecl, v: &PropValue) -> String {
    match (&d.kind, v) {
        (PropType::Mode, v) => {
            let m = v.as_i64().unwrap_or(0) as u32 & 0o7777;
            format!("{} ({m:o})", mode::text(m))
        }
        (PropType::Principal, PropValue::Principal { id, name: Some(n) }) => format!("{n} ({id})"),
        (PropType::Size, v) => v.as_i64().map(|b| xcmd_core::fmt::size(b.max(0) as u64)).unwrap_or_default(),
        _ => field_text(d, v).replace('\n', "; "),
    }
}

/// The change a field asks for, or None when it is as it was.
fn parse_field(d: &PropDecl, original: &str, text: &str) -> Result<Option<PropChange>, String> {
    let text = text.trim();
    if text == original.trim() {
        return Ok(None);
    }
    let bad = || format!("{}: “{text}” can't be used", d.label);
    let change = match d.kind {
        PropType::Flag => PropChange::Set(PropValue::Bool(yes(text).ok_or_else(|| format!("{}: type yes or no", d.label))?)),
        PropType::DateTime => PropChange::Set(PropValue::Int(props::parse_local_time(text).ok_or_else(|| format!("{}: type a date as YYYY-MM-DD HH:MM", d.label))?)),
        PropType::Mode => match (mode::parse(text), mode::parse_change(text)) {
            (Some(m), _) => PropChange::Mode(ModeChange::same(ModeOp::Set(m))),
            (None, Some((add, remove))) => PropChange::Mode(ModeChange::same(ModeOp::Change { add, remove })),
            _ => return Err(format!("{}: type 644, rw-r--r-- or u+x,go-w", d.label)),
        },
        PropType::Principal if text.is_empty() => return Err(bad()),
        PropType::Principal => PropChange::Set(PropValue::Text(text.to_owned())),
        PropType::Number => {
            let n: f64 = text.parse().map_err(|_| bad())?;
            PropChange::Set(if n.fract() == 0.0 { PropValue::Int(n as i64) } else { PropValue::Float(n) })
        }
        PropType::Choice => {
            let c = d
                .choices
                .iter()
                .find(|c| c.key.eq_ignore_ascii_case(text) || c.label.eq_ignore_ascii_case(text))
                .ok_or_else(|| format!("{}: one of {}", d.label, d.choices.iter().map(|c| c.key.as_str()).collect::<Vec<_>>().join(", ")))?;
            PropChange::Set(PropValue::Text(c.key.clone()))
        }
        _ => PropChange::Set(PropValue::Text(text.to_owned())),
    };
    Ok(Some(change))
}

impl App {
    /// Alt+Enter: asks the plugin for the values of the marked items (or
    /// the one under the cursor); the form opens when they are in.
    pub(super) fn start_properties(&mut self) {
        if self.operation.is_some() {
            self.message = "An operation is already running; press Esc to cancel it".into();
            return;
        }
        let panel = &self.panels[self.active];
        if panel.listing.path.is_empty() || panel.request.is_some() {
            self.message = "Open a folder and wait for its listing first".into();
            return;
        }
        let host = &self.hosts[panel.plugin];
        if !host.info.supports(op::PROPS) {
            self.message = format!("{} has no properties to show", host.info.name);
            return;
        }
        let mut items = Vec::new();
        for row in (0..panel.listing.len()).filter_map(|i| panel.listing.get(i)) {
            let selected = if panel.marked.is_empty() {
                panel.selected_name() == Some(row.entry.name.as_str())
            } else {
                panel.marked.contains(&row.entry.name)
            };
            if selected {
                items.push((row.entry.name.clone(), if row.entry.is_dir() { Kind::Dir } else { Kind::File }));
            }
        }
        if items.is_empty() {
            self.message = "Select an item first".into();
            return;
        }
        let id = host.next_id();
        let names = items.iter().map(|(n, _)| n.clone()).collect();
        let path = panel.listing.path.clone();
        if let Err(e) = host.send(&Request::Props { id, path: path.clone(), names }) {
            self.message = format!("Could not ask for properties: {e}");
            return;
        }
        self.message = "Reading properties…".into();
        let sel = Selection::new(host.info.props.clone(), items);
        self.pending.insert(id, Pending::Props { plugin: panel.plugin, path, sel: Box::new(sel) });
    }

    /// Values for a Properties form being read.
    pub(super) fn props_values(&mut self, id: u64, items: Vec<PropItem>) {
        if let Some(Pending::Props { sel, .. }) = self.pending.get_mut(&id) {
            for item in items {
                sel.got(item);
            }
        }
    }

    /// The values are in: the form.
    pub(super) fn open_properties_form(&mut self, plugin: usize, path: String, sel: Selection) {
        self.message.clear();
        let host = &self.hosts[plugin];
        let can_set = host.info.supports(op::SET_PROPS);
        let (files, dirs) = sel.counts();
        let mut lines = vec![match sel.items.as_slice() {
            [one] => format!("{} in {path}", one.name),
            _ => format!("{files} file(s), {dirs} folder(s) in {path}"),
        }];
        let mut decls = Vec::new();
        let mut fields = Vec::new();
        let mut original = Vec::new();
        for d in &sel.decls {
            let merged = sel.merged(&d.key);
            if matches!(merged, Merged::Absent) {
                continue;
            }
            let editable = can_set && d.editable() && d.kind != PropType::Map;
            if editable {
                let text = match merged {
                    Merged::Same(v) => field_text(d, v),
                    _ => String::new(),
                };
                let label = match (&d.kind, merged) {
                    (_, Merged::Mixed) => format!("{} (differs; leave empty to keep)", d.label),
                    (PropType::Flag, _) => format!("{} (yes/no)", d.label),
                    (PropType::Mode, _) => format!("{} (644, rw-r--r-- or u+x,go-w)", d.label),
                    (PropType::DateTime, _) => format!("{} (YYYY-MM-DD HH:MM)", d.label),
                    _ => d.label.clone(),
                };
                fields.push(FormField { key: d.key.clone(), label, value: text.clone(), secret: false, required: false, ..Default::default() });
                original.push((d.key.clone(), text));
                decls.push(d.clone());
                if let (PropType::Mode, Merged::Same(v)) = (&d.kind, merged) {
                    lines.push(format!("{}: {}", d.label, shown_text(d, v)));
                }
            } else {
                let shown = match merged {
                    Merged::Same(v) => shown_text(d, v),
                    _ => "(differs between items)".into(),
                };
                if !shown.is_empty() {
                    lines.push(format!("{}: {shown}", d.label));
                }
            }
        }
        if dirs > 0 && decls.iter().any(|d| d.recurse) {
            fields.push(FormField {
                key: INSIDE.into(),
                label: "Also inside the folders (yes/no)".into(),
                value: "no".into(),
                secret: false,
                required: false,
                ..Default::default()
            });
            original.push((INSIDE.into(), "no".into()));
        }
        if fields.is_empty() {
            lines.push(if can_set { "Nothing here can be changed.".into() } else { "These properties can't be changed here.".into() });
        } else {
            lines.push("A field left as it is keeps each item's own value.".into());
        }
        let names = sel.items.iter().map(|i| i.name.clone()).collect();
        let folders = sel.items.iter().filter(|i| i.kind == Kind::Dir).map(|i| i.name.clone()).collect();
        let draft = Draft::properties(plugin, path, names, folders, PropsDraft { decls, original, changes: None });
        let choices = if fields.is_empty() {
            vec![Choice::new("cancel", "Close")]
        } else {
            vec![Choice::new("start", "Apply"), Choice::new("cancel", "Cancel")]
        };
        self.forms.push_back(Form {
            plugin,
            id: host.next_id(),
            q: 0,
            title: "Properties".into(),
            message: lines.join("\n"),
            sections: Vec::new(),
            fields,
            choices,
            focus: 0,
            scroll: None,
            error: None,
            target: FormTarget::Operation(draft),
        });
    }

    /// Apply in a Properties form: the changes it asks for, asked about
    /// once more if they can't be undone; or, once answered, sent.
    /// Ok(None): handled (nothing to send yet); Ok(Some): send these.
    pub(super) fn check_properties(
        &mut self,
        form_id: u64,
        draft: &Draft,
        values: &HashMap<String, String>,
    ) -> Result<Option<Changes>, String> {
        let p = draft.props.as_ref().ok_or("not a Properties form")?;
        if let Some(ready) = &p.changes {
            return Ok(Some(ready.clone()));
        }
        let mut changes = Vec::new();
        for d in &p.decls {
            let original = p.original.iter().find(|(k, _)| *k == d.key).map_or("", |(_, t)| t.as_str());
            let text = values.get(&d.key).map_or(original, String::as_str);
            if let Some(c) = parse_field(d, original, text)? {
                changes.push((d.key.clone(), c));
            }
        }
        if changes.is_empty() {
            return Err("Nothing changed: edit a field, or press Esc".into());
        }
        let inside = values.get(INSIDE).map(|t| yes(t).ok_or("Also inside the folders: type yes or no")).transpose()?.unwrap_or(false);
        let recurse = inside && !draft.folders.is_empty() && changes.iter().any(|(k, _)| p.decls.iter().any(|d| d.key == *k && d.recurse));
        let confirms: Vec<String> = p
            .decls
            .iter()
            .filter(|d| changes.iter().any(|(k, _)| *k == d.key))
            .filter_map(|d| d.confirm.clone())
            .fold(Vec::new(), |mut v, t| {
                if !v.contains(&t) {
                    v.push(t);
                }
                v
            });
        if !recurse && confirms.is_empty() {
            return Ok(Some((changes, recurse)));
        }
        // Once more, saying what can't be undone.
        let mut lines = vec![format!("Change {} item(s){}?", draft.names.len(), if recurse { " and everything inside the folders" } else { "" })];
        let labels: Vec<&str> = changes.iter().filter_map(|(k, _)| p.decls.iter().find(|d| d.key == *k)).map(|d| d.label.as_str()).collect();
        lines.push(format!("Changing: {}", labels.join(", ")));
        if recurse {
            lines.push("Links inside are changed themselves, never what they point to.".into());
        }
        lines.extend(confirms);
        lines.push("This can't be undone.".into());
        let mut ready = draft.clone();
        if let Some(p) = &mut ready.props {
            p.changes = Some((changes, recurse));
        }
        self.forms.push_back(Form {
            plugin: draft.plugin,
            id: form_id,
            q: 0,
            title: "Change properties".into(),
            message: lines.join("\n"),
            sections: Vec::new(),
            fields: Vec::new(),
            choices: vec![Choice::new("start", "Apply"), Choice::new("cancel", "Cancel")],
            focus: 1,
            scroll: None,
            error: None,
            target: FormTarget::Operation(ready),
        });
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::group;

    #[test]
    fn fields_become_changes() {
        let mode_decl = PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS).recurse();
        assert_eq!(parse_field(&mode_decl, "644", "644").unwrap(), None);
        assert_eq!(parse_field(&mode_decl, "644", "600").unwrap(), Some(PropChange::Mode(ModeChange::same(ModeOp::Set(0o600)))));
        assert_eq!(
            parse_field(&mode_decl, "", "u+x").unwrap(),
            Some(PropChange::Mode(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0 })))
        );
        assert!(parse_field(&mode_decl, "", "nope").is_err());
        let flag = PropDecl::new("hidden", "Hidden", PropType::Flag, group::ATTRIBUTES).recurse();
        assert_eq!(parse_field(&flag, "no", "Yes").unwrap(), Some(PropChange::Set(PropValue::Bool(true))));
        assert!(parse_field(&flag, "no", "maybe").is_err());
        let class = PropDecl::new("storage_class", "Storage class", PropType::Choice, "s3").edit().choices(&[("STANDARD_IA", "Standard-IA")]);
        assert_eq!(parse_field(&class, "STANDARD", "standard-ia").unwrap(), Some(PropChange::Set(PropValue::Text("STANDARD_IA".into()))));
        let date = PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit();
        assert!(matches!(parse_field(&date, "", "2026-12-10 22:29").unwrap(), Some(PropChange::Set(PropValue::Int(_)))));
        assert_eq!(field_text(&mode_decl, &PropValue::Int(0o755)), "755");
        assert_eq!(shown_text(&mode_decl, &PropValue::Int(0o755)), "rwxr-xr-x (755)");
    }
}
