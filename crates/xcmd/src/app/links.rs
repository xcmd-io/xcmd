//! Creating symbolic and hard links (Ctrl+Shift+F5), and what their
//! requests answer.

use super::*;

impl XcmdApp {
    /// Asks for the name of a link to the item under the cursor (or the one
    /// selected) of the active panel, made in the other panel's folder if
    /// that shows a folder of the same plugin, else beside the item; a
    /// symbolic link, or with `hard`, a hard link.
    pub(super) fn start_link(&mut self, ctx: &egui::Context, hard: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let kind = if hard { "Hard links" } else { "Symbolic links" };
        let p = self.panel(self.active);
        if p.is_drives() || p.is_plugin_list() {
            return self.toast(format!("{kind} can't be made here; open a folder to link to what is in it"));
        }
        let plugin = p.plugin;
        let supported = self.hosts[plugin].as_ref().is_some_and(|h| h.info.supports(if hard { op::HARDLINK } else { op::SYMLINK }));
        if !supported {
            return self.toast(format!("{kind} can't be created here"));
        }
        let mut targets = p.targets();
        if targets.len() > 1 {
            return self.toast("A link is made to one item: select only one, or none to link to the one under the cursor");
        }
        let Some((name, is_dir)) = targets.pop() else {
            return self.toast("Put the cursor on an item to link to it");
        };
        if hard && is_dir {
            return self.toast("Folders can't have hard links; create a symbolic link instead");
        }
        let sep = p.sep.clone();
        let target = path::join(&p.listing.path, &name, &sep);
        // An item found by Find files is in a folder below the results'.
        let (mut own_dir, mut item) = (p.listing.path.clone(), name.clone());
        if p.results.is_some() {
            if let Some(i) = name.rfind(sep.as_str()) {
                own_dir = path::join(&own_dir, &name[..i], &sep);
                item = name[i + sep.len()..].to_owned();
            }
        }
        let other = self.panel(1 - self.active);
        let shows_folder = |t: &Panel| t.plugin == plugin && t.results.is_none() && !t.listing.path.is_empty();
        let (uid, dir) = if shows_folder(other) && other.listing.path != own_dir {
            (other.uid, other.listing.path.clone())
        } else {
            (p.uid, own_dir.clone())
        };
        // Beside the item, its own name is taken.
        let text = if dir == own_dir {
            match split_ext(&item, is_dir) {
                (stem, "") => format!("{stem} (link)"),
                (stem, ext) => format!("{stem} (link).{ext}"),
            }
        } else {
            item.clone()
        };
        // One dialog per link: the command again brings it back to the front.
        let same = |w: &PromptFor| {
            matches!(w, PromptFor::Link { uid: u, dir: d, target: t, hard: h } if *u == uid && *d == dir && *t == target && *h == hard)
        };
        if self.focus_prompt(ctx, same) {
            return;
        }
        let prompt = Prompt::new(
            PromptText {
                title: format!("{} to {item}", if hard { "Hard link" } else { "Symbolic link" }),
                context_label: "Link to",
                context: target.clone(),
                context_is_dir: is_dir,
                label: "Link name",
                action: "Create",
                busy_action: "Creating…",
            },
            text,
        )
        .context_icon(self.item_icon_at(plugin, &own_dir, &item, is_dir))
        .for_item_name(is_dir);
        self.open_prompt(ctx, PromptFor::Link { uid, dir, target, hard }, prompt);
    }

    /// The check of a link's name as typed in its dialog: the plugin's
    /// rules, and not taken in folder `dir` as `tab` shows it.
    pub(super) fn check_link_name(rules: &NameRules, tab: Option<&Panel>, dir: &str, t: &str) -> Result<Option<String>, String> {
        rules.check(t)?;
        if tab.is_some_and(|tab| tab.listing.path == dir && tab.listing.row_by_name(t).is_some()) {
            return Err(format!("“{t}” already exists"));
        }
        Ok(Some(format!("Created in {dir}")))
    }

    pub(super) fn link_done(&mut self, req: u64, uid: u64, dir: &str, hard: bool, name: Option<String>) {
        if let Some(k) = self.prompt_of(req) {
            self.prompts.remove(k);
        }
        let kind = if hard { "hard link" } else { "symbolic link" };
        match name {
            Some(name) => {
                self.select_after_op(uid, dir, &name);
                self.toast(format!("Created {kind} “{name}” in {dir}"));
            }
            None => self.toast(format!("Created {kind}")),
        }
    }

    pub(super) fn link_failed(&mut self, req: u64, code: Option<String>, message: String) {
        // A name to correct keeps the dialog open; otherwise (the item or
        // the folder gone, no permission…) another name won't help.
        let fixable = matches!(code.as_deref(), Some(code::EXISTS | code::INVALID_NAME));
        match self.prompt_of(req) {
            Some(k) if fixable => {
                let o = &mut self.prompts[k];
                o.req = None;
                o.prompt.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
            Some(k) => {
                self.prompts.remove(k);
                self.toast(message);
            }
            None => self.toast(message),
        }
    }
}
