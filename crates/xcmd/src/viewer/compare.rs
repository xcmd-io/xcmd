use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use xcmd_core::view::diff::{self, Diff, Options, Pair};

/// The comparison's bar below both sides' status bars.
const COMPARE_BAR_H: f32 = 30.0;

#[derive(Clone, PartialEq, Eq)]
struct SourceKey {
    file: usize,
    version: u64,
    encoding: Encoding,
    format: Option<FormatKind>,
    len: u64,
}

/// The largest file compared as text: its lines are all kept in memory.
const MAX_TEXT_BYTES: u64 = 64 << 20;
/// The largest file compared in Hex (a row for every 16 bytes).
const MAX_HEX_BYTES: u64 = 16 << 20;

struct Job {
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<Diff, String>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Comparison {
    pub right: Viewer,
    active: usize,
    initialized: bool,
    inline: bool,
    key: Option<(Mode, [Option<SourceKey>; 2], diff::Options)>,
    job: Option<Job>,
    result: Option<Diff>,
    error: Option<String>,
    rows: Vec<Pair>,
    starts: Vec<u64>,
    projection: Option<(bool, bool, [usize; 2])>,
    top: u64,
    hscroll: usize,
    hit: Option<(usize, usize, usize, bool)>,
    widest: usize,
    wheel: f32,
    changed: usize,
    dragging: Option<usize>,
    /// In a window of its own (else in the panels: F3 moves it to one).
    in_window: bool,
    /// Where the changes are, in visual rows (from, to) and which side has
    /// them (0: removed, 1: added, 2: both), for the overview in the right
    /// side's scrollbar.
    marks: Vec<(u64, u64, u8)>,
    /// In a window: the left side's share of the width (its splitter).
    split: f32,
    /// What doesn't count as a difference (Text only), and how many rows
    /// are the same, changed, deleted and new.
    opts: diff::Options,
    counts: diff::Counts,
    /// The options were changed in the bar (for the app to remember).
    opts_changed: bool,
}

impl Comparison {
    pub fn new(ctx: &egui::Context, target: Target) -> Self {
        let mut right = Viewer::new(ctx);
        right.follow(target);
        Self {
            right,
            active: 0,
            initialized: false,
            inline: false,
            key: None,
            job: None,
            result: None,
            error: None,
            rows: Vec::new(),
            starts: vec![0],
            projection: None,
            top: 0,
            hscroll: 0,
            hit: None,
            widest: 0,
            wheel: 0.0,
            changed: 0,
            dragging: None,
            in_window: true,
            marks: Vec::new(),
            split: 0.5,
            opts: diff::Options::default(),
            counts: diff::Counts::default(),
            opts_changed: false,
        }
    }

    /// Starts with these options (the ones remembered in the settings).
    pub fn set_options(&mut self, opts: diff::Options) {
        self.opts = opts;
    }

    /// The options, if changed in the bar since last asked.
    pub fn take_changed_options(&mut self) -> Option<diff::Options> {
        std::mem::take(&mut self.opts_changed).then_some(self.opts)
    }

    /// Both files in one column (else side by side).
    pub fn is_inline(&self) -> bool {
        self.inline
    }

    pub fn set_in_window(&mut self, in_window: bool) {
        self.in_window = in_window;
    }

    /// Swaps the sides (Ctrl+U): the left file goes to the right and is
    /// *after*. The active file stays active, and it is compared again.
    pub fn swap(&mut self, left: &mut Viewer) {
        std::mem::swap(left, &mut self.right);
        self.active = 1 - self.active;
    }

    pub fn input(&mut self, left: &mut Viewer, event: &egui::Event) -> Option<Option<Action>> {
        let typing = self.active_viewer(left).find.as_ref().is_some_and(|f| f.typing);
        if matches!(event, egui::Event::Key { key: Key::U, pressed: true, modifiers, .. }
            if modifiers.command && !modifiers.shift && !modifiers.alt)
        {
            self.swap(left);
            return Some(None);
        }
        if matches!(event, egui::Event::Key { key: Key::F, pressed: true, modifiers, .. } if modifiers.is_none())
            && !typing
            && self.active_viewer(left).goto.is_none()
            && self.active_viewer(left).enc_menu.is_none()
            && left.mode == Mode::Text
            && (left.format_kind.is_some() || self.right.format_kind.is_some())
        {
            left.toggle_format(true);
            self.right.format = left.format;
            self.hscroll = 0;
            return Some(None);
        }
        let viewer = if self.active == 0 { &mut *left } else { &mut self.right };
        if matches!(event, egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if modifiers.is_none())
            && viewer.find.is_none()
            && viewer.goto.is_none()
            && viewer.enc_menu.is_none()
        {
            self.active = 1 - self.active;
            return Some(None);
        }
        let before = (viewer.mode, viewer.wrap, viewer.format);
        let action = viewer.input(event, self.in_window);
        self.sync_controls(left, before);
        action
    }

    fn sync_controls(&mut self, left: &mut Viewer, before: (Mode, bool, bool)) {
        let viewer = self.active_viewer(left);
        let after = (viewer.mode, viewer.wrap, viewer.format);
        if before != after {
            let other = if self.active == 0 { &mut self.right } else { left };
            (other.mode, other.wrap, other.format) = after;
            if after.0 == Mode::Image {
                self.inline = false;
            }
            self.hscroll = 0;
        }
    }

    fn sources(&mut self, left: &mut Viewer, ctx: &egui::Context) -> Result<Option<[Option<SourceKey>; 2]>, String> {
        let mut keys = [None, None];
        let mut images = true;
        let mut texts = true;
        for (side, viewer) in [&mut *left, &mut self.right].into_iter().enumerate() {
            viewer.promote(ctx);
            viewer.finish_copy(ctx);
            if matches!(viewer.target, Target::Nothing) {
                continue;
            }
            let Some(view) = viewer.shown.clone() else { return Ok(None) };
            let mut state = view.state();
            match &mut *state {
                FileState::Opening => return Ok(None),
                FileState::Failed(e) => return Err(format!("{}: {e}", viewer.shown_name())),
                FileState::Open { doc, detected, version, change, error, .. } => {
                    if let Some(e) = error {
                        return Err(format!("{}: {e}", viewer.shown_name()));
                    }
                    let encoding = viewer.encoding.unwrap_or(detected.encoding);
                    doc.set_encoding(encoding);
                    viewer.detect_format(&view, doc, *version, *change);
                    if viewer.format_source.is_none() && !doc.is_empty() {
                        viewer.loader.want(&view, vec![0]);
                    }
                    images &= detected.image.is_some();
                    texts &= detected.kind == Kind::Text;
                    keys[side] = Some(SourceKey {
                        file: Arc::as_ptr(&view) as usize,
                        version: *version,
                        encoding,
                        format: viewer.format.then_some(viewer.format_kind).flatten(),
                        len: doc.len(),
                    });
                }
            }
        }
        if !self.initialized {
            let mode = if images {
                Mode::Image
            } else if texts {
                Mode::Text
            } else {
                Mode::Hex
            };
            left.mode = mode;
            self.right.mode = mode;
            if keys[self.active].is_none() {
                self.active = 1 - self.active;
            }
            self.initialized = true;
        }
        Ok(Some(keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path: &std::path::Path) -> Target {
        Target::File { path: path.to_string_lossy().into_owned(), name: path.file_name().unwrap().to_string_lossy().into_owned() }
    }

    fn frame(compare: &mut Comparison, left: &mut Viewer, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1100.0, 620.0))), events, ..Default::default() },
            |ui| {
                ui.input_mut(|i| i.events.retain(|e| compare.input(left, e).is_none()));
                compare.show(left, ui, &Theme::light());
            },
        )
    }

    fn ready(compare: &mut Comparison, left: &mut Viewer, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            frame(compare, left, ctx, vec![]).drop_without_applying_deltas();
            assert!(compare.error.is_none(), "{:?}", compare.error);
            if compare.result.is_some() && compare.job.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "comparison did not finish");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    fn click(compare: &mut Comparison, left: &mut Viewer, ctx: &egui::Context, label: &str) {
        let output = frame(compare, left, ctx, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.pos + t.galley.size() / 2.0),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing button {label}"));
        output.drop_without_applying_deltas();
        for pressed in [true, false] {
            frame(
                compare,
                left,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
                ],
            )
            .drop_without_applying_deltas();
        }
    }

    fn key(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    #[test]
    fn diff_uses_one_header_with_layouts_on_the_left_and_the_active_file_path() {
        let dir = tempfile::tempdir().unwrap();
        let (before, after) = (dir.path().join("before"), dir.path().join("after"));
        std::fs::create_dir(&before).unwrap();
        std::fs::create_dir(&after).unwrap();
        let (a, b) = (before.join("before.json"), after.join("after.json"));
        std::fs::write(&a, "{\"a\":1}\n").unwrap();
        std::fs::write(&b, "{\"a\":2}\n").unwrap();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&a));
        let mut compare = Comparison::new(&ctx, target(&b));
        ready(&mut compare, &mut left, &ctx);
        let mut diff = frame(&mut compare, &mut left, &ctx, vec![]);
        let normal_ctx = egui::Context::default();
        let normal = normal_ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1100.0, 620.0))), ..Default::default() },
            |ui| {
                let outer = ui.available_rect_before_wrap();
                let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
                left.header(
                    ui,
                    header,
                    &Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false },
                    true,
                    false,
                    &mut Vec::new(),
                );
            },
        );
        let labels = |output: &egui::FullOutput| {
            let mut labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if ["Text", "Hex", "Format", "Wrap"].contains(&t.galley.text()) => {
                        let format = &t.galley.job.sections[0].format;
                        Some((t.pos.x, t.galley.text().to_owned(), format.font_id.clone(), format.color, t.galley.size()))
                    }
                    _ => None,
                })
                .collect();
            labels.sort_by(|a, b| a.0.total_cmp(&b.0));
            labels.into_iter().map(|(_, label, font, color, size)| (label, font, color, size)).collect::<Vec<_>>()
        };
        assert_eq!(labels(&diff), labels(&normal), "button order, fonts, colors and label dimensions must match");
        let text: Vec<_> = diff
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            })
            .collect();
        for absent in ["Image", "Search (/)", "Close"] {
            assert!(!text.contains(&absent), "{absent} must not appear in a text comparison window");
        }
        // Both names, the active one standing out (folders, shortened to
        // fit, follow them in a window).
        let name_color = |output: &egui::FullOutput, name: &str| {
            output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == name => Some(t.galley.job.sections[0].format.color),
                _ => None,
            })
        };
        assert_eq!(text.iter().filter(|&&s| s == "before.json").count(), 1);
        assert_eq!(text.iter().filter(|&&s| s == "after.json").count(), 1);
        assert!(text.contains(&"↔"));
        assert_eq!(name_color(&diff, "before.json"), Some(Theme::light().text));
        assert_eq!(name_color(&diff, "after.json"), Some(Theme::light().muted));
        let header_id = egui::Id::unique(("xcmd-viewer-header", left.uid));
        assert!(ctx.read_response(header_id.with("close")).is_none());
        assert!(ctx.read_response(header_id.with("pop")).is_none());
        let layout_id = egui::Id::unique(("xcmd-diff-header", left.uid));
        let side_by_side = ctx.read_response(layout_id.with("side-by-side")).unwrap().rect;
        let inline = ctx.read_response(layout_id.with("inline")).unwrap().rect;
        let text_button = ctx.read_response(header_id.with("text")).unwrap().rect;
        let path = ctx.read_response(egui::Id::unique(("xcmd-diff-names", left.uid))).unwrap().rect;
        assert!(path.right() < side_by_side.left() && side_by_side.right() < inline.left() && inline.right() < text_button.left());
        let row_id = egui::Id::unique(("diff-line", left.uid, 0_usize, 0_usize, 0_usize));
        let row = ctx.read_response(row_id).unwrap().rect;
        assert_eq!(row.top(), text_button.center().y + HEADER_H / 2.0 + 1.0, "body starts directly below the only header");
        let tree = diff.platform_output.accesskit_update.take().unwrap();
        for tip in ["Text (1)", "Hex (2)", "Wrap long lines (W)", "Format JSON, XML, HTML, CSS, JS/JSX or TS/TSX (display only) (F)"] {
            assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some(tip)), "missing shared tooltip: {tip}");
        }
        diff.drop_without_applying_deltas();
        normal.drop_without_applying_deltas();
        let switched = frame(&mut compare, &mut left, &ctx, vec![key(Key::Tab, Modifiers::NONE)]);
        let colors = [name_color(&switched, "before.json"), name_color(&switched, "after.json")];
        switched.drop_without_applying_deltas();
        assert_eq!(colors, [Some(Theme::light().muted), Some(Theme::light().text)], "now the right file stands out");
        assert_eq!(compare.active, 1);
        assert!(compare.right.enc_button.is_positive(), "encoding uses the active side's ordinary footer button");
        frame(&mut compare, &mut left, &ctx, vec![key(Key::E, Modifiers::NONE)]).drop_without_applying_deltas();
        assert!(compare.right.enc_menu.is_some() && left.enc_menu.is_none());
    }

    #[test]
    fn ctrl_u_swaps_the_sides() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "same\nold\n").unwrap();
        std::fs::write(&b, "same\nnew\nmore\n").unwrap();
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&a));
        let mut compare = Comparison::new(&ctx, target(&b));
        ready(&mut compare, &mut left, &ctx);
        assert_eq!(compare.result.as_ref().unwrap().lines.each_ref().map(|l| l.len()), [2, 3]);
        assert_eq!(compare.active, 0);
        frame(&mut compare, &mut left, &ctx, vec![key(Key::U, Modifiers::COMMAND)]).drop_without_applying_deltas();
        assert_eq!(left.target(), &target(&b));
        assert_eq!(compare.right.target(), &target(&a));
        assert_eq!(compare.active, 1, "the active file stays active");
        ready(&mut compare, &mut left, &ctx);
        assert_eq!(compare.result.as_ref().unwrap().lines.each_ref().map(|l| l.len()), [3, 2], "compared again, the other way round");
    }

    #[test]
    fn paired_text_controls_compare_formatted_content_wrap_and_copy_originals() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.json"), dir.path().join("b.json"));
        let value = "long text ".repeat(40);
        let original = format!("{{\"a\":\"{value}\",\"b\":1}}\n");
        std::fs::write(&a, &original).unwrap();
        std::fs::write(&b, format!("{{\n  \"a\":\"{value}\",\n  \"b\":1\n}}\n")).unwrap();
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&a));
        let mut compare = Comparison::new(&ctx, target(&b));
        ready(&mut compare, &mut left, &ctx);
        assert!(compare.changed > 0);
        click(&mut compare, &mut left, &ctx, "Format");
        ready(&mut compare, &mut left, &ctx);
        assert!(left.format && compare.right.format);
        assert_eq!(compare.changed, 0, "formatting-only differences must disappear");
        frame(&mut compare, &mut left, &ctx, vec![key(Key::ArrowRight, Modifiers::NONE); 200]).drop_without_applying_deltas();
        assert!(compare.hscroll > 0, "keyboard navigation must reveal the caret on long unwrapped lines");
        click(&mut compare, &mut left, &ctx, "Wrap");
        assert!(left.wrap && compare.right.wrap);
        assert!(compare.starts.last().unwrap() > &(compare.rows.len() as u64));
        click(&mut compare, &mut left, &ctx, "Inline");
        assert!(compare.inline);
        assert_eq!(compare.rows.len(), compare.result.as_ref().unwrap().pairs.len());
        let command = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
        frame(&mut compare, &mut left, &ctx, vec![key(Key::A, command)]).drop_without_applying_deltas();
        frame(&mut compare, &mut left, &ctx, vec![egui::Event::Copy]).drop_without_applying_deltas();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = frame(&mut compare, &mut left, &ctx, vec![]);
            let copied = output.platform_output.commands.iter().any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == &original));
            output.drop_without_applying_deltas();
            if copied {
                break;
            }
            assert!(Instant::now() < deadline, "copy must return the original source");
            std::thread::sleep(Duration::from_millis(3));
        }
        frame(&mut compare, &mut left, &ctx, vec![egui::Event::Text("/".into()), egui::Event::Text("long".into())])
            .drop_without_applying_deltas();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            frame(&mut compare, &mut left, &ctx, vec![]).drop_without_applying_deltas();
            if left.current_match().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "search must find original source bytes");
            std::thread::sleep(Duration::from_millis(3));
        }
        left.close_find();
        click(&mut compare, &mut left, &ctx, "Hex");
        ready(&mut compare, &mut left, &ctx);
        assert_eq!((left.mode, compare.right.mode), (Mode::Hex, Mode::Hex));
        assert!(compare.inline && compare.changed > 0);
        assert!(compare.result.as_ref().unwrap().lines[0][0].text.starts_with("7B 22 61"));
        click(&mut compare, &mut left, &ctx, "Side by side");
        assert!(!compare.inline);
        assert_eq!(std::fs::read_to_string(a).unwrap(), original);
    }

    #[test]
    fn image_pairs_remain_side_by_side_and_can_switch_back_to_text() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        for path in [&a, &b] {
            image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])).save(path).unwrap();
        }
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&a));
        let mut compare = Comparison::new(&ctx, target(&b));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            frame(&mut compare, &mut left, &ctx, vec![]).drop_without_applying_deltas();
            if matches!(left.picture, Some(Picture::Ready(_))) && matches!(compare.right.picture, Some(Picture::Ready(_))) {
                break;
            }
            assert!(Instant::now() < deadline, "both images must decode");
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!((left.mode, compare.right.mode), (Mode::Image, Mode::Image));
        click(&mut compare, &mut left, &ctx, "Inline");
        assert!(!compare.inline, "inline is disabled for images");
        click(&mut compare, &mut left, &ctx, "Text");
        ready(&mut compare, &mut left, &ctx);
        assert_eq!((left.mode, compare.right.mode), (Mode::Text, Mode::Text));
        assert_eq!(compare.changed, 0);
        click(&mut compare, &mut left, &ctx, "Inline");
        assert!(compare.inline);
        click(&mut compare, &mut left, &ctx, "Image");
        assert_eq!((left.mode, compare.right.mode), (Mode::Image, Mode::Image));
        assert!(!compare.inline, "image mode must show the side-by-side layout as selected");
    }

    #[test]
    fn remote_pairs_refresh_when_the_local_side_changes() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "remote");
        let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        std::fs::write(&path, "hello\n").unwrap();
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&path));
        let mut compare =
            Comparison::new(&ctx, Target::RemoteFile { path: "/notes.txt".into(), name: "notes.txt".into(), host: RemoteHost(host) });
        ready(&mut compare, &mut left, &ctx);
        assert_eq!(compare.changed, 0);
        std::fs::write(&path, "changed\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            frame(&mut compare, &mut left, &ctx, vec![]).drop_without_applying_deltas();
            assert!(compare.error.is_none(), "{:?}", compare.error);
            if compare.result.is_some() && compare.changed > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "changed files must rebuild their comparison");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(compare.result.as_ref().unwrap().lines[0][0].text, "changed");
    }

    #[test]
    fn selecting_inline_additions_copies_from_the_correct_file() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("old.txt"), dir.path().join("new.txt"));
        std::fs::write(&a, "same\nold\n").unwrap();
        std::fs::write(&b, "same\nnew\n").unwrap();
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        left.follow(target(&a));
        let mut compare = Comparison::new(&ctx, target(&b));
        ready(&mut compare, &mut left, &ctx);
        click(&mut compare, &mut left, &ctx, "Inline");
        let row = compare.rows.iter().position(|p| p.sides == [None, Some(1)]).unwrap();
        let id = egui::Id::unique(("diff-line", left.uid, 1_usize, row, 0_usize));
        let rect = ctx.read_response(id).expect("inline added row").rect;
        let font = FontId::monospace(FONT_SIZE);
        let char_w = ctx.fonts_mut(|f| f.layout_no_wrap("0".into(), font, Color32::WHITE)).size().x;
        let pos = pos2(rect.left() + PAD + 3.0 * char_w, rect.center().y);
        for pressed in [true, false] {
            frame(
                &mut compare,
                &mut left,
                &ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
                ],
            )
            .drop_without_applying_deltas();
        }
        assert_eq!(compare.active, 1);
        assert_eq!(compare.right.caret, 5);
        frame(&mut compare, &mut left, &ctx, vec![key(Key::ArrowRight, Modifiers::SHIFT)]).drop_without_applying_deltas();
        assert_eq!(compare.right.selection(), (5, 6));
        frame(&mut compare, &mut left, &ctx, vec![egui::Event::Copy]).drop_without_applying_deltas();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = frame(&mut compare, &mut left, &ctx, vec![]);
            let copied = output.platform_output.commands.iter().any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "n"));
            output.drop_without_applying_deltas();
            if copied {
                break;
            }
            assert!(Instant::now() < deadline, "copy must use the right file, not the left replacement");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn one_sided_files_are_added_but_unreadable_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only.txt");
        std::fs::write(&path, "only on right\n").unwrap();
        let ctx = egui::Context::default();
        let mut left = Viewer::new(&ctx);
        let mut compare = Comparison::new(&ctx, target(&path));
        ready(&mut compare, &mut left, &ctx);
        assert_eq!(compare.active, 1);
        assert_eq!(compare.result.as_ref().unwrap().pairs[0].sides, [None, Some(0)]);
        compare.right.follow(target(&dir.path().join("missing.txt")));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            frame(&mut compare, &mut left, &ctx, vec![]).drop_without_applying_deltas();
            if compare.error.is_some() {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(compare.result.is_none(), "read errors must not become an empty side");
    }
}
impl Comparison {
    fn start(&mut self, left: &Viewer, keys: [Option<SourceKey>; 2], ctx: &egui::Context) {
        let key = (left.mode, keys.clone(), self.opts);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        self.job = None;
        self.key = Some(key);
        self.result = None;
        self.error = None;
        self.projection = None;
        self.hit = None;
        self.top = 0;
        if left.mode == Mode::Image {
            return;
        }
        let views = [left.shown.clone(), self.right.shown.clone()];
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let hex = left.mode == Mode::Hex;
        // A diff keeps every display line of both files in memory, so huge
        // files are refused rather than filling it (hex rows take more per byte).
        let limit: u64 = if hex { MAX_HEX_BYTES } else { MAX_TEXT_BYTES };
        if let Some(side) = (0..2).find(|&s| keys[s].as_ref().is_some_and(|k| k.len > limit)) {
            let which = ["left", "right"][side];
            let what = if hex { "in Hex" } else { "as text" };
            self.error = Some(format!("the {which} file is larger than {} MB, too large to compare {what}", limit >> 20));
            return;
        }
        // (Whitespace, case and line ends are text's: hex rows are compared as they are.)
        let opts = if hex { diff::Options::default() } else { self.opts };
        let spawned = std::thread::Builder::new().name("xcmd-diff".into()).spawn(move || {
            let result = (|| {
                let mut lines = [Vec::new(), Vec::new()];
                for side in 0..2 {
                    if let (Some(view), Some(key)) = (&views[side], &keys[side]) {
                        let mut source = view.open_source().map_err(|e| e.to_string())?;
                        if source.len() != key.len {
                            return Err("File changed while starting comparison".to_owned());
                        }
                        lines[side] = diff::snapshot(&mut *source, key.encoding, if hex { None } else { key.format }, hex, &stop)
                            .map_err(|e| e.to_string())?;
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    return Err("Comparison cancelled".to_owned());
                }
                Ok(Diff::with_options(lines, opts))
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => self.job = Some(Job { cancel, rx }),
            Err(e) => self.error = Some(format!("Couldn't start comparison: {e}")),
        }
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        match job.rx.try_recv() {
            Ok(Ok(diff)) => {
                self.widest = diff.lines.iter().flatten().map(|l| l.chars).max().unwrap_or(0);
                self.changed = diff.pairs.iter().filter(|p| !p.equal).count();
                self.counts = diff.counts();
                self.result = Some(diff);
                self.job = None;
            }
            Ok(Err(e)) => {
                self.error = Some(e);
                self.job = None;
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some("The comparison worker stopped".into());
                self.job = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    /// In a window: true when it is to close.
    pub fn show(&mut self, left: &mut Viewer, ui: &mut Ui, theme: &Theme) -> bool {
        self.draw(left, ui, theme, None).contains(&Action::Close)
    }

    /// In the panels (Shift+F3 in compare mode): across both, each file
    /// where its panel's list was, split at the panels' splitter (`gap`, its
    /// left and right edge). The app draws the surface and border round
    /// it; the header has close and pop-out buttons, as the quick view's.
    pub fn show_in_panels(&mut self, left: &mut Viewer, ui: &mut Ui, theme: &Theme, gap: (f32, f32)) -> Vec<Action> {
        self.draw(left, ui, theme, Some(gap))
    }

    fn draw(&mut self, left: &mut Viewer, ui: &mut Ui, theme: &Theme, gap: Option<(f32, f32)>) -> Vec<Action> {
        match self.sources(left, ui.ctx()) {
            Ok(Some(keys)) => self.start(left, keys, ui.ctx()),
            Ok(None) => {}
            Err(e) => {
                self.job = None;
                self.result = None;
                self.error = Some(e);
            }
        }
        self.poll();
        let outer = ui.available_rect_before_wrap();
        ui.allocate_rect(outer, Sense::hover());
        let painter = ui.painter().clone();
        if gap.is_none() {
            painter.rect_filled(outer, 0.0, theme.panel);
        }
        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        // At the bottom: the comparison's bar across both sides, and above
        // it each side's own status bar, as in the viewer.
        let compare_bar = Rect::from_min_max(pos2(outer.left(), outer.bottom() - COMPARE_BAR_H), outer.max);
        let footer = Rect::from_min_max(pos2(outer.left(), compare_bar.top() - FOOTER_H), pos2(outer.right(), compare_bar.top()));
        for y in [header.bottom(), footer.top(), compare_bar.top()] {
            painter.hline(outer.left() + 1.0..=outer.right() - 1.0, y, Stroke::new(1.0, theme.border));
        }
        let look = Look { theme, focused: true, in_window: gap.is_none(), attached: None, joined: gap.is_some() };
        let actions = self.header(left, ui, header, &look);
        // Header changes are applied to the comparison before any old rows can be drawn.
        match self.sources(left, ui.ctx()) {
            Ok(Some(keys)) => self.start(left, keys, ui.ctx()),
            Ok(None) => {}
            Err(e) => {
                self.job = None;
                self.result = None;
                self.error = Some(e);
            }
        }
        let viewer = self.active_viewer(left);
        let has_bar = viewer.find.is_some() || viewer.goto.is_some();
        let body = Rect::from_min_max(
            pos2(outer.left() + 1.0, header.bottom() + 1.0),
            pos2(outer.right() - 1.0, footer.top() - 1.0 - if has_bar { FIND_H + 1.0 } else { 0.0 }),
        );
        // In a window, a splitter of its own between the sides (in the
        // panels, theirs is): drag it to resize them, double-click it to
        // make them equal again. Inline, there are no sides.
        let mut hot = false;
        let gap = match gap {
            Some(g) => Some(g),
            None if !self.inline => {
                let w = outer.width().max(1.0);
                let least = 120.0_f32.min(w / 2.0);
                let mid = (outer.left() + self.split * w).clamp(outer.left() + least, outer.right() - least);
                let g = (mid - 2.0, mid + 2.0);
                let grip = Rect::from_x_y_ranges(g.0 - 2.0..=g.1 + 2.0, header.bottom()..=footer.top());
                let resp = ui.interact(grip, egui::Id::unique(("xcmd-diff-split", left.uid)), Sense::click_and_drag());
                if let (true, Some(p)) = (resp.dragged(), resp.interact_pointer_pos()) {
                    self.split = ((p.x - outer.left()) / w).clamp(0.1, 0.9);
                }
                if resp.double_clicked() {
                    self.split = 0.5;
                }
                // (Not while something else is dragged across it.)
                let elsewhere = ui.ctx().dragged_id().is_some_and(|d| d != resp.id) || (ui.input(|i| i.pointer.primary_down()) && !resp.dragged() && !resp.is_pointer_button_down_on());
                hot = (resp.hovered() && !elsewhere) || resp.dragged();
                if hot {
                    ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                }
                Some(g)
            }
            None => None,
        };
        // A line between the sides, where the splitter is (lit while it is
        // pointed at or dragged).
        if let Some((g0, g1)) = gap.filter(|_| !self.inline) {
            let line = if hot { Stroke::new(4.0, theme.border_active) } else { Stroke::new(1.0, theme.border) };
            painter.vline((g0 + g1) / 2.0, header.bottom() + 1.0..=compare_bar.top() - 1.0, line);
        }
        // Where the status bars meet: at the splitter, or (inline) halfway.
        let (foot_end, foot_start) = match gap.filter(|_| !self.inline) {
            Some(g) => g,
            None => {
                let mid = footer.center().x;
                painter.vline(mid, footer.top() + 1.0..=footer.bottom() - 1.0, Stroke::new(1.0, theme.border));
                (mid, mid)
            }
        };
        if left.mode == Mode::Image {
            self.images(left, ui, body, theme, gap);
        } else if let Some(e) = &self.error {
            ui.painter().text(
                body.left_top() + vec2(PAD, PAD),
                Align2::LEFT_TOP,
                format!("Can't compare: {e}"),
                FontId::proportional(14.0),
                theme.error,
            );
        } else if self.result.is_none() {
            ui.painter().text(body.center(), Align2::CENTER_CENTER, "Comparing…", FontId::proportional(14.0), theme.muted);
        } else {
            self.body(left, ui, body, theme, gap);
        }
        let viewer = self.active_viewer(left);
        if has_bar {
            let bar = Rect::from_min_max(pos2(body.left(), body.bottom() + 1.0), pos2(body.right(), footer.top() - 1.0));
            painter.hline(outer.left() + 1.0..=outer.right() - 1.0, bar.top() - 0.5, Stroke::new(1.0, theme.border));
            if viewer.goto.is_some() {
                viewer.goto_bar(ui, bar, &look);
            } else {
                viewer.find_bar(ui, bar, &look);
            }
        }
        // Each side's status bar: its encoding (a button, as in the viewer),
        // its line ends, its size or kind. The line ends are of the whole
        // file once it is compared (as text, not formatted); till then, of
        // what the side has read, as in the viewer.
        let compared_ends = self.result.as_ref().filter(|_| left.mode == Mode::Text && !left.format).map(|d| {
            d.lines.each_ref().map(|lines| {
                let crlf = lines.iter().filter(|l| l.ending == 2).count() as u64;
                let lf = lines.iter().filter(|l| l.ending == 1).count() as u64;
                LineEnds::of(crlf, lf)
            })
        });
        for (side, viewer) in [&mut *left, &mut self.right].into_iter().enumerate() {
            let rect = if side == 0 {
                Rect::from_min_max(footer.min, pos2(foot_end, footer.bottom()))
            } else {
                Rect::from_min_max(pos2(foot_start, footer.top()), footer.max)
            };
            let file = viewer.shown.as_ref().and_then(|view| match &*view.state() {
                FileState::Open { doc, detected, .. } => {
                    let ends = compared_ends.map_or_else(|| doc.line_ends(), |e| e[side]);
                    Some((doc.encoding(), *detected, doc.len(), ends))
                }
                _ => None,
            });
            let status = file.map_or_else(
                || if matches!(viewer.target, Target::Nothing) { "Not on this side".to_owned() } else { String::new() },
                |(encoding, detected, len, _)| {
                    if viewer.mode == Mode::Text {
                        fmt::size(len)
                    } else {
                        describe(&detected, encoding, viewer.mode, len, None)
                    }
                },
            );
            viewer.footer(ui, rect, theme, file.map(|f| (f.0, f.3)), file.map(|f| f.1), status, String::new());
        }
        self.compare_bar(left.mode, ui, compare_bar, theme);
        let viewer = self.active_viewer(left);
        viewer.a11y_focus(ui.ctx());
        viewer.just_typed = None;
        viewer.after_alt = false;
        actions
    }

    /// The bar below both sides: how many rows are new, deleted, changed and
    /// the same (each in the colour of its rows' marks), and (in Text) what
    /// doesn't count as a difference.
    fn compare_bar(&mut self, mode: Mode, ui: &mut Ui, rect: Rect, theme: &Theme) {
        let painter = ui.painter().with_clip_rect(rect);
        let y = rect.center().y;
        let id = egui::Id::unique(("xcmd-diff-bar", self.right.uid));
        // From the right: the options.
        let mut x = rect.right() - 8.0;
        if mode == Mode::Text {
            let font = FontId::proportional(12.5);
            let o = self.opts;
            let switches = [
                ("Case", "Ignore case", o.ignore_case, Options { ignore_case: !o.ignore_case, ..o }),
                ("Whitespace", "Ignore whitespace (spaces and tabs anywhere in a line)", o.ignore_whitespace, Options {
                    ignore_whitespace: !o.ignore_whitespace,
                    ..o
                }),
                ("Line ends", "Ignore line ends (CRLF and LF are the same)", o.ignore_line_ends, Options {
                    ignore_line_ends: !o.ignore_line_ends,
                    ..o
                }),
            ];
            for (label, tip, on, toggled) in switches {
                let w = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), theme.text)).size().x + 16.0;
                let (r, clicked) = header_button(ui, theme, id.with(label), &mut x, y, w, on, true, tip, Ak::Toggle(on));
                painter.text(r.center(), Align2::CENTER_CENTER, label, font.clone(), theme.text);
                if clicked {
                    self.opts = toggled;
                    self.opts_changed = true;
                    ui.ctx().request_repaint();
                }
            }
            x -= painter.text(pos2(x, y), Align2::RIGHT_CENTER, "Ignore:", font.clone(), theme.muted).width() + 8.0;
        }
        // From the left: what was found.
        let end = x - 8.0;
        let mut at = rect.left() + 12.0;
        let font = FontId::proportional(13.0);
        let mut said = Vec::new();
        if let Some(e) = &self.error {
            let text = format!("Can't compare: {e}");
            painter.text(pos2(at, y), Align2::LEFT_CENTER, &text, font, theme.error);
            said.push(text);
        } else if self.result.is_none() {
            if mode != Mode::Image {
                painter.text(pos2(at, y), Align2::LEFT_CENTER, "Comparing…", font, theme.muted);
                said.push("Comparing".to_owned());
            }
        } else {
            let n = self.counts;
            if n.new + n.deleted + n.changed == 0 {
                painter.text(pos2(at, y), Align2::LEFT_CENTER, "No differences", font.clone(), theme.muted);
                said.push("No differences".to_owned());
            }
            let counts = [
                ("+", n.new, "new", theme.added),
                ("−", n.deleted, "deleted", theme.removed),
                ("~", n.changed, "changed", theme.changed),
                ("=", n.same, "same", theme.muted),
            ];
            for (mark, count, what, color) in counts.into_iter().filter(|_| n.new + n.deleted + n.changed > 0) {
                let galley = ui.fonts_mut(|f| f.layout_no_wrap(format!("{mark} {count} {what}"), font.clone(), color));
                let w = galley.size().x;
                if at + w > end {
                    break;
                }
                painter.galley(pos2(at, y - galley.size().y / 2.0), galley, color);
                at += w + 18.0;
                said.push(format!("{count} {what}"));
            }
            // Past the time limit the rest was paired up roughly: say so.
            if self.result.as_ref().is_some_and(|d| d.coarse) {
                let note = "Roughly: too many differences to find the fewest";
                let galley = ui.fonts_mut(|f| f.layout_no_wrap(note.to_owned(), font.clone(), theme.muted));
                if at + galley.size().x <= end {
                    painter.galley(pos2(at, y - galley.size().y / 2.0), galley, theme.muted);
                }
                said.push(note.to_owned());
            }
        }
        ui.ctx().accesskit_node_builder(id.with("counts"), |b| {
            b.set_role(egui::accesskit::Role::Label);
            b.set_label(format!("Compared: {}", said.join(", ")));
            b.set_bounds(ak(Rect::from_min_max(pos2(rect.left() + 12.0, rect.top()), pos2(end.max(rect.left() + 13.0), rect.bottom()))));
        });
    }

    fn header(&mut self, left: &mut Viewer, ui: &mut Ui, header: Rect, look: &Look<'_>) -> Vec<Action> {
        let theme = look.theme;
        let id = egui::Id::unique(("xcmd-diff-header", left.uid));
        let format = left.format_kind.is_some() || self.right.format_kind.is_some();
        let has_file = left.shown_kind().is_some() || self.right.shown_kind().is_some();
        let viewer = self.active_viewer(left);
        let before = (viewer.mode, viewer.wrap, viewer.format);
        let is_image = viewer.shown_kind().is_some_and(|(_, image)| image);
        let mut actions = Vec::new();
        let mut x = viewer.header_controls(ui, header, look, has_file, is_image, format, &mut actions) - 6.0;
        self.sync_controls(left, before);
        let y = header.center().y;
        for (key, label, width, on, enabled, tip) in [
            ("inline", "Inline", 52.0, self.inline, left.mode != Mode::Image, "Compare files inline"),
            ("side-by-side", "Side by side", 90.0, !self.inline, true, "Compare files side by side"),
        ] {
            let (rect, clicked) = header_button(ui, theme, id.with(key), &mut x, y, width, on, enabled, tip, Ak::Radio(on));
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(12.5),
                if enabled { theme.text } else { theme.disabled },
            );
            if clicked {
                self.inline = key == "inline";
            }
        }
        let names = [left.shown_name(), self.right.shown_name()];
        let both = !names[0].is_empty() && !names[1].is_empty();
        // Both files: of different names, or (in a window, where nothing
        // else says where they are) in different folders.
        if both && (names[0] != names[1] || look.in_window) {
            self.header_files(left, ui, header, look, x, &names);
        } else {
            self.active_viewer(left).header_name(ui, header, look, x);
        }
        actions
    }

    /// Both files in the header, "before ↔ after" (as VS Code names a diff):
    /// their names, the one with the cursor in the text colour (one name if
    /// they are the same), and in a window their folders after them (one
    /// folder for both once, at the end). What
    /// doesn't fit is shortened, the folders first (from their start); the
    /// whole paths show when hovered.
    fn header_files(&self, left: &Viewer, ui: &mut Ui, header: Rect, look: &Look<'_>, right: f32, names: &[String; 2]) {
        let theme = look.theme;
        let y = header.center().y;
        let (name_font, folder_font) = (FontId::proportional(15.0), FontId::proportional(12.5));
        let targets = [left.target(), self.right.target()];
        let path = |t: &Target| match t {
            Target::File { path, .. } | Target::RemoteFile { path, .. } => path.clone(),
            _ => String::new(),
        };
        let paths = [path(targets[0]), path(targets[1])];
        let sep = |t: &Target| if matches!(t, Target::RemoteFile { .. }) { "/" } else { std::path::MAIN_SEPARATOR_STR };
        // What is drawn, in order: (text, font, colour, is a folder, side).
        let name_color = |side: usize| if side == self.active { theme.text } else { theme.muted };
        let mut pieces: Vec<(String, FontId, Color32, bool, usize)> = Vec::new();
        let same = names[0] == names[1];
        let folders = [parent_of(&paths[0]).to_owned(), parent_of(&paths[1]).to_owned()];
        // One folder for both: said once, at the end.
        let one_folder = folders[0] == folders[1];
        let folder = |side: usize, pieces: &mut Vec<(String, FontId, Color32, bool, usize)>| {
            if look.in_window && !folders[side].is_empty() {
                pieces.push((folders[side].clone(), folder_font.clone(), theme.muted, true, side));
            }
        };
        for side in 0..2 {
            if side == 1 && !(same && one_folder) {
                pieces.push(("↔".to_owned(), name_font.clone(), theme.muted, false, 2));
            }
            if !(same && side == 1) {
                let color = if same { theme.text } else { name_color(side) };
                pieces.push((names[side].clone(), name_font.clone(), color, false, side));
            }
            if !one_folder || side == 1 {
                folder(side, &mut pieces);
            }
        }
        const GAP: f32 = 10.0;
        let natural: Vec<f32> =
            pieces.iter().map(|(t, f, c, ..)| ui.fonts_mut(|fonts| fonts.layout_no_wrap(t.clone(), f.clone(), *c)).size().x).collect();
        let room = (right - header.left() - 20.0).max(60.0);
        let mut widths = natural;
        let mut over = widths.iter().sum::<f32>() + GAP * (pieces.len().saturating_sub(1)) as f32 - room;
        // Shrinks the pieces `which` picks, each down to `least`, in
        // proportion to what each can give.
        let shrink = |widths: &mut Vec<f32>, over: &mut f32, which: &dyn Fn(usize) -> bool, least: f32| {
            let can: f32 = (0..widths.len()).filter(|&k| which(k)).map(|k| (widths[k] - least).max(0.0)).sum();
            if *over <= 0.0 || can <= 0.0 {
                return;
            }
            let take = over.min(can);
            for k in (0..widths.len()).filter(|&k| which(k)) {
                let give = (widths[k] - least).max(0.0);
                widths[k] -= take * give / can;
            }
            *over -= take;
        };
        shrink(&mut widths, &mut over, &|k| pieces[k].3, 40.0);
        shrink(&mut widths, &mut over, &|k| !pieces[k].3 && pieces[k].4 < 2, 30.0);
        let mut x = header.left() + 12.0;
        let mut hover = Rect::NOTHING;
        for (k, (text, font, color, folder, side)) in pieces.iter().enumerate() {
            let galley = if *folder {
                crate::panel::elide_start(ui, text, font.clone(), *color, widths[k])
            } else if *side < 2 {
                crate::panel::elide_name(ui, text, font.clone(), *color, false, widths[k], sep(targets[*side])).0
            } else {
                ui.fonts_mut(|f| f.layout_no_wrap(text.clone(), font.clone(), *color))
            };
            let r = Rect::from_min_size(pos2(x, y - galley.size().y / 2.0), galley.size());
            ui.painter().galley(r.min, galley, *color);
            hover = hover.union(r);
            x = r.right() + GAP;
        }
        let id = egui::Id::unique(("xcmd-diff-names", left.uid));
        let resp = ui.interact(hover, id, Sense::hover());
        let said = if same { format!("{} compared", names[0]) } else { format!("{} compared with {}", names[0], names[1]) };
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &said));
        resp.on_hover_text(format!("Before: {}\nAfter: {}", paths[0], paths[1]));
    }

    fn active_viewer<'a>(&'a mut self, left: &'a mut Viewer) -> &'a mut Viewer {
        if self.active == 0 {
            left
        } else {
            &mut self.right
        }
    }

    fn images(&mut self, left: &mut Viewer, ui: &mut Ui, body: Rect, theme: &Theme, gap: Option<(f32, f32)>) {
        let (end, start) = gap.unwrap_or((body.center().x, body.center().x));
        for (side, viewer) in [left, &mut self.right].into_iter().enumerate() {
            viewer.focused = side == self.active && ui.input(|i| i.focused);
            let rect = Rect::from_min_max(
                pos2(if side == 0 { body.left() } else { start }, body.top()),
                pos2(if side == 0 { end } else { body.right() }, body.bottom()),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                if viewer.shown.is_some() {
                    viewer.file_body(ui, rect, theme, &viewer.shown.clone().expect("shown image"));
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label("Not on this side");
                    });
                }
                if ui.rect_contains_pointer(rect) && ui.input(|i| i.pointer.any_pressed()) {
                    self.active = side;
                }
            });
        }
    }

    /// The rows, and where each starts in screen lines: wrapped, a row is
    /// as many lines as its longer side takes at that side's width
    /// (`columns`, of each side).
    fn project(&mut self, wrap: bool, columns: [usize; 2]) {
        let key = (self.inline, wrap, columns);
        if self.projection == Some(key) {
            return;
        }
        let Some(diff) = &self.result else { return };
        self.rows = diff.rows(self.inline);
        self.starts.clear();
        self.starts.push(0);
        for pair in &self.rows {
            let height = pair
                .sides
                .iter()
                .enumerate()
                .filter_map(|(s, i)| i.map(|i| if wrap { diff.lines[s][i].chars.div_ceil(columns[s].max(1)).max(1) as u64 } else { 1 }))
                .max()
                .unwrap_or(1);
            self.starts.push(self.starts.last().copied().unwrap_or(0) + height);
        }
        self.marks.clear();
        for (row, pair) in self.rows.iter().enumerate().filter(|(_, p)| !p.equal) {
            let kind = match pair.sides {
                [Some(_), None] => 0,
                [None, Some(_)] => 1,
                _ => 2,
            };
            let (from, to) = (self.starts[row], self.starts[row + 1]);
            match self.marks.last_mut() {
                Some(m) if m.1 == from && m.2 == kind => m.1 = to,
                _ => self.marks.push((from, to, kind)),
            }
        }
        self.projection = Some(key);
    }

    fn body(&mut self, left: &mut Viewer, ui: &mut Ui, body: Rect, theme: &Theme, gap: Option<(f32, f32)>) {
        let font = FontId::monospace(FONT_SIZE);
        let char_w = ui.fonts_mut(|f| f.layout_no_wrap("0".into(), font.clone(), theme.text)).size().x;
        let gutter = if left.mode == Mode::Hex { 12.0 } else { 3.0 } * char_w;
        // Where each side is, and how wide (its scrollbars included):
        // halves, or (in the panels) split at the splitter. Each side has a
        // scrollbar down its right edge and one along its bottom, kept in step
        // with the other side's (as VS Code does).
        let sides: [(f32, f32); 2] = match gap {
            _ if self.inline => [(body.left(), body.width()); 2],
            Some((g0, g1)) => [(body.left(), g0 - body.left()), (g1, body.right() - g1)],
            None => {
                let half = body.width() / 2.0;
                [(body.left(), half), (body.left() + half, half)]
            }
        };
        let text_w = |s: usize| (sides[s].1 - BAR_W).max(1.0);
        let cols_of = |s: usize| ((text_w(s) - gutter - PAD * 2.0) / char_w).floor().max(1.0) as usize;
        let side_cols = [cols_of(0), cols_of(1)];
        // Each side shows as much as fits in it; wrapped, a row is as tall as
        // its longer side (so the rows stay aligned).
        let columns = side_cols[0].min(side_cols[1]);
        let wrap = left.mode == Mode::Text && left.wrap;
        self.project(wrap, side_cols);
        let visible = ((body.height() - BAR_W) / LINE_H).floor().max(1.0) as u64;
        let max_top = self.starts.last().copied().unwrap_or(0).saturating_sub(visible);
        for (side, viewer) in [(&mut *left), &mut self.right].into_iter().enumerate() {
            viewer.focused = side == self.active && ui.input(|i| i.focused);
            viewer.visible = visible as usize;
            viewer.format_waiting = false;
            viewer.asked.clear();
            if let Some(view) = viewer.shown.clone() {
                if let FileState::Open { doc, detected, version, .. } = &mut *view.state() {
                    doc.begin_format_frame((viewer.mode == Mode::Text && viewer.format).then_some(viewer.format_kind).flatten());
                    viewer.syntax.set_source((viewer.mode == Mode::Text).then(|| highlight::Source {
                        file: Arc::as_ptr(&view) as usize,
                        version: *version,
                        encoding: doc.encoding(),
                        name: viewer.shown_name(),
                        dark: theme.dark,
                        bg: theme.panel,
                    }));
                    viewer.file_ops(ui.ctx(), &view, doc, detected);
                    let mut want = Vec::new();
                    let caret = viewer.caret;
                    let go = viewer.ops.iter().any(|op| matches!(op, Op::GoTo(..)));
                    if viewer.mode == Mode::Text {
                        viewer.text_ops(doc, wrap.then_some(side_cols[side]), visible as usize, &mut want);
                    } else {
                        viewer.hex_ops(doc.len(), 16, visible as usize);
                    }
                    if go || viewer.caret != caret {
                        viewer.reveal = true;
                    }
                    viewer.asked.extend(want);
                    viewer.caret = viewer.caret.min(doc.len());
                    viewer.anchor = viewer.anchor.min(doc.len());
                }
            }
        }
        let viewer = self.active_viewer(left);
        let pending = std::mem::take(&mut viewer.pending);
        let jump = viewer.jump.take();
        let reveal = std::mem::take(&mut viewer.reveal) || jump.is_some();
        let end = std::mem::take(&mut viewer.to_end);
        let caret = viewer.caret;
        self.top = self.top.saturating_add_signed(pending).min(max_top);
        if end {
            self.top = max_top;
        }
        if reveal {
            let diff = self.result.as_ref().expect("diff");
            let target = diff.lines[self.active].partition_point(|line| line.from <= caret).saturating_sub(1);
            if let Some(row) = self.rows.iter().position(|p| p.sides[self.active] == Some(target)) {
                let mut at = self.starts[row];
                let line = &diff.lines[self.active][target];
                let pos = line.pos;
                let chars = line.chars;
                let from = line.from;
                let column = if left.mode == Mode::Hex {
                    let in_chars = self.active_viewer(left).in_chars;
                    Some((caret.saturating_sub(from)) as usize * if in_chars { 1 } else { 3 } + if in_chars { 49 } else { 0 })
                } else {
                    let viewer = self.active_viewer(left);
                    let mut column = None;
                    if let Some(view) = viewer.shown.clone() {
                        if let FileState::Open { doc, .. } = &mut *view.state() {
                            match text::row_layout(doc, pos.row) {
                                Ok(layout) => {
                                    let index = layout.index_of(caret.saturating_sub(pos.row) as u32);
                                    let range = layout.line_range(pos.sub, None);
                                    column = Some(index.saturating_sub(range.start).min(range.len()));
                                }
                                Err(e) => {
                                    let mut want = Vec::new();
                                    viewer.wait_for_text(e, &mut want);
                                    viewer.asked.extend(want);
                                    viewer.reveal = true;
                                }
                            }
                        }
                    }
                    column
                };
                let columns = side_cols[self.active];
                if let Some(column) = column {
                    if wrap {
                        at += (column / columns).min(chars.saturating_sub(1) / columns) as u64;
                    } else if column < self.hscroll {
                        self.hscroll = column;
                    } else if column >= self.hscroll + columns {
                        self.hscroll = column.saturating_sub(columns - 1);
                    }
                }
                if at < self.top {
                    self.top = at;
                } else if at >= self.top + visible {
                    self.top = at.saturating_sub(visible / 2).min(max_top);
                }
            }
        }
        let over = ui.rect_contains_pointer(body);
        if over {
            let delta = ui.input(|i| i.smooth_scroll_delta);
            self.wheel -= delta.y / LINE_H;
            let rows = self.wheel.trunc() as i64;
            self.wheel -= rows as f32;
            self.top = self.top.saturating_add_signed(rows).min(max_top);
            if !wrap {
                self.hscroll = self.hscroll.saturating_add_signed((-delta.x / char_w).round() as isize);
            }
        }
        let shown_sides: &[usize] = if self.inline { &[1] } else { &[0, 1] };
        // All its scrollbars' thumbs are see-through, as the right one's
        // must be over the marks.
        left.see_through = true;
        self.right.see_through = true;
        let total = self.starts.last().copied().unwrap_or(1).max(1);
        // The changes, in the right side's scrollbar (a click there goes to
        // one), muted, and under its thumb, which lets them show through.
        let right_track = Rect::from_min_max(
            pos2(sides[1].0 + sides[1].1 - BAR_W, body.top()),
            pos2(sides[1].0 + sides[1].1, body.bottom() - BAR_W),
        );
        let mut mark_hit = None;
        {
            let painter = ui.painter().with_clip_rect(right_track);
            let h = right_track.height();
            let click = ui.input(|i| if i.pointer.primary_clicked() { i.pointer.interact_pos() } else { None });
            for &(from, to, kind) in &self.marks {
                let y0 = right_track.top() + from as f32 / total as f32 * h;
                let y1 = (right_track.top() + to as f32 / total as f32 * h).max(y0 + 2.0);
                let color = match kind {
                    0 => theme.removed,
                    1 => theme.added,
                    _ => theme.changed,
                };
                let r = Rect::from_min_max(pos2(right_track.left() + 2.0, y0), pos2(right_track.right() - 2.0, y1));
                painter.rect_filled(r, 1.0, color.gamma_multiply(0.45));
                if click.is_some_and(|p| right_track.contains(p) && p.y >= y0 - 2.0 && p.y <= y1 + 2.0) {
                    mark_hit = Some(from);
                }
            }
        }
        // Down each side: in step (the rows are aligned).
        let fraction = if max_top == 0 { 0.0 } else { self.top as f64 / max_top as f64 };
        for &side in shown_sides {
            let (x, w) = sides[side];
            let track = Rect::from_min_max(pos2(x + w - BAR_W, body.top()), pos2(x + w, body.bottom() - BAR_W));
            let viewer = if side == 0 { &mut *left } else { &mut self.right };
            match viewer.scrollbar(ui, track, fraction, visible as f64 / total as f64, theme) {
                Some(ScrollTo::Fraction(f)) => self.top = (f * max_top as f64).round() as u64,
                Some(ScrollTo::Page(n)) => self.top = self.top.saturating_add_signed(n * visible as i64).min(max_top),
                None => {}
            }
        }
        if let Some(from) = mark_hit {
            self.top = from.saturating_sub(visible / 3).min(max_top);
        }
        // Along each side: in step, from the same column; each as long as
        // that side shows.
        if !wrap {
            let widest = self.widest;
            let max = widest.saturating_sub(columns);
            self.hscroll = self.hscroll.min(max);
            for &side in shown_sides {
                let (x, w) = sides[side];
                let cols = side_cols[side];
                let own_max = widest.saturating_sub(cols);
                let track = Rect::from_min_max(pos2(x, body.bottom() - BAR_W), pos2(x + w - BAR_W, body.bottom()));
                let viewer = if side == 0 { &mut *left } else { &mut self.right };
                let at = if own_max == 0 { 0.0 } else { (self.hscroll.min(own_max) as f64 / own_max as f64).min(1.0) };
                match viewer.bar(ui, track, at, cols as f64 / widest.max(1) as f64, theme, true) {
                    Some(ScrollTo::Fraction(f)) => self.hscroll = ((f * own_max as f64).round() as usize).min(max),
                    Some(ScrollTo::Page(n)) => self.hscroll = self.hscroll.saturating_add_signed(n as isize * cols as isize).min(max),
                    None => {}
                }
            }
        }
        let uid = left.uid;
        let mut at = self.top;
        for visual in 0..visible {
            let row = self.starts.partition_point(|&start| start <= at).saturating_sub(1);
            let Some(pair) = self.rows.get(row).copied() else { break };
            let sub = (at - self.starts[row]) as usize;
            let y = body.top() + visual as f32 * LINE_H;
            for side in 0..2 {
                if self.inline {
                    let drawn = if pair.sides[self.active].is_some() { self.active } else { 1 - self.active };
                    if side != drawn {
                        continue;
                    }
                }
                let rect = Rect::from_min_size(pos2(sides[side].0, y), vec2(text_w(side), LINE_H));
                let columns = side_cols[side];
                let viewer = if side == 0 { &mut *left } else { &mut self.right };
                let Some(index) = pair.sides[side] else { continue };
                let line = &self.result.as_ref().expect("diff").lines[side][index];
                let start = if wrap { sub * columns } else { self.hscroll };
                if wrap && sub > 0 && start >= line.chars {
                    continue;
                }
                let offset = pos2(rect.left() + PAD + gutter, y);
                let clip = rect.intersect(body).intersect(ui.clip_rect());
                let painter = ui.painter().with_clip_rect(clip);
                if !pair.equal {
                    let color = if side == 0 { theme.removed } else { theme.added };
                    painter.rect_filled(rect, 0.0, color.gamma_multiply(if theme.dark { 0.18 } else { 0.12 }));
                }
                let sign = if pair.equal {
                    " "
                } else if side == 0 {
                    "−"
                } else {
                    "+"
                };
                let label = if viewer.mode == Mode::Hex { format!("{sign}{:08X}", line.from) } else { sign.to_owned() };
                painter.text(pos2(rect.left() + PAD, y + LINE_H / 2.0), Align2::LEFT_CENTER, label, font.clone(), theme.muted);
                let piece: String = line.text.chars().skip(start).take(columns).collect();
                Self::draw_text(viewer, ui, &painter, line, start, columns, offset, char_w, &font, theme);
                let resp = ui.interact(rect, egui::Id::unique(("diff-line", uid, side, row, sub)), Sense::click_and_drag());
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, format!("{sign} {piece}")));
                let pointer = ui.input(|i| i.pointer.interact_pos());
                let pressed = ui.input(|i| i.pointer.primary_pressed());
                let down = ui.input(|i| i.pointer.primary_down());
                if let Some(pos) = pointer.filter(|p| rect.contains(*p)) {
                    if pressed || down && self.dragging == Some(side) {
                        self.active = side;
                        if pressed {
                            self.dragging = Some(side);
                        }
                        if let Some(find) = &mut viewer.find {
                            find.typing = false;
                        }
                        let col = ((pos.x - offset.x) / char_w).round().max(0.0) as usize + start;
                        self.hit = Some((side, index, col, !pressed || ui.input(|i| i.modifiers.shift)));
                    }
                }
            }
            at += 1;
        }
        self.resolve_hit(left, ui.ctx());
        if !ui.input(|i| i.pointer.primary_down()) {
            self.dragging = None;
        }
        for viewer in [left, &mut self.right] {
            if viewer.format_waiting {
                ui.ctx().request_repaint();
            }
            viewer.asked.sort_unstable();
            viewer.asked.dedup();
            if let Some(view) = &viewer.shown {
                viewer.loader.want(view, viewer.asked.clone());
            }
        }
    }

    fn resolve_hit(&mut self, left: &mut Viewer, ctx: &egui::Context) {
        let Some((side, index, col, extend)) = self.hit else { return };
        let line = &self.result.as_ref().expect("diff").lines[side][index];
        let viewer = if side == 0 { left } else { &mut self.right };
        let offset = if viewer.mode == Mode::Hex {
            viewer.in_chars = col >= 49;
            Some((line.from + if col < 49 { col / 3 } else { col - 49 } as u64).min(line.to))
        } else if let Some(view) = viewer.shown.clone() {
            let mut state = view.state();
            if let FileState::Open { doc, .. } = &mut *state {
                match text::row_layout(doc, line.pos.row) {
                    Ok(layout) => {
                        let range = layout.line_range(line.pos.sub, None);
                        Some(line.pos.row + u64::from(layout.rel_at((range.start + col).min(range.end))))
                    }
                    Err(e) => {
                        let mut want = Vec::new();
                        viewer.wait_for_text(e, &mut want);
                        viewer.asked.extend(want);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(offset) = offset {
            viewer.caret = offset;
            if !extend {
                viewer.anchor = offset;
            }
            viewer.goal = None;
            self.hit = None;
            ctx.request_repaint();
        }
    }
}

impl Comparison {
    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        viewer: &mut Viewer,
        ui: &Ui,
        painter: &egui::Painter,
        line: &diff::Line,
        start: usize,
        columns: usize,
        at: Pos2,
        char_w: f32,
        font: &FontId,
        theme: &Theme,
    ) {
        let (from, to) = viewer.selection();
        let color = if viewer.focused { theme.selection } else { theme.selection_inactive };
        let blink = viewer.shows_caret() && crate::caret::visible(ui.ctx(), (viewer.uid, viewer.caret, viewer.anchor, viewer.mode));
        if viewer.mode == Mode::Hex {
            let current = viewer.current_match();
            for col in start..(start + columns).min(line.chars) {
                let byte = line.from + if col < 49 { col / 3 } else { col - 49 } as u64;
                let x = at.x + (col - start) as f32 * char_w;
                if byte >= from && byte < to && byte < line.to {
                    painter.rect_filled(Rect::from_min_size(pos2(x, at.y), vec2(char_w, LINE_H)), 0.0, color);
                } else if current.is_some_and(|(a, b)| byte >= a && byte < b) {
                    painter.rect_filled(Rect::from_min_size(pos2(x, at.y), vec2(char_w, LINE_H)), 0.0, mark_color(theme));
                }
            }
            let piece: String = line.text.chars().skip(start).take(columns).collect();
            painter.text(at + vec2(0.0, LINE_H / 2.0), Align2::LEFT_CENTER, piece, font.clone(), theme.text);
            if blink && viewer.caret >= line.from && viewer.caret < line.to {
                let col = (viewer.caret - line.from) as usize * 3;
                if col >= start && col <= start + columns {
                    painter.vline(at.x + (col - start) as f32 * char_w, at.y..=at.y + LINE_H, Stroke::new(1.5, theme.text));
                }
            }
            return;
        }
        if let Some(view) = viewer.shown.clone() {
            if let FileState::Open { doc, .. } = &mut *view.state() {
                match text::row_layout(doc, line.pos.row) {
                    Ok(layout) => {
                        let range = layout.line_range(line.pos.sub, None);
                        let begin = (range.start + start).min(range.end);
                        let end = (begin + columns).min(range.end);
                        let index = |off: u64| layout.index_of(off.saturating_sub(line.pos.row).min(u64::from(layout.content)) as u32);
                        let x = |index: usize| at.x + (index.saturating_sub(begin)) as f32 * char_w;
                        let highlight_range = |a: u64, b: u64, color| {
                            if b <= line.pos.row || a >= line.pos.row + u64::from(layout.len) {
                                return;
                            }
                            let first = index(a).max(begin);
                            let last = index(b).min(end);
                            if first < last {
                                painter.rect_filled(Rect::from_min_max(pos2(x(first), at.y), pos2(x(last), at.y + LINE_H)), 0.0, color);
                            }
                        };
                        for (a, b) in viewer.marks(doc, line.from, line.to.saturating_sub(line.from)) {
                            highlight_range(a, b, mark_color(theme));
                        }
                        highlight_range(from, to, color);
                        let spans = viewer.syntax.row(line.pos.row);
                        if let Some(spans) = spans {
                            let galley = painter.layout_job(highlight::layout(&layout.cells[begin..end], &spans, font, theme.text));
                            painter.galley(at + vec2(0.0, (LINE_H - galley.size().y) / 2.0), galley, theme.text);
                        } else {
                            let piece: String = layout.cells[begin..end].iter().map(|c| c.ch).collect();
                            painter.text(at + vec2(0.0, LINE_H / 2.0), Align2::LEFT_CENTER, piece, font.clone(), theme.text);
                        }
                        if blink && viewer.caret >= line.pos.row && viewer.caret <= line.pos.row + u64::from(layout.content) {
                            let caret = index(viewer.caret);
                            if layout.line_of(caret, None) == line.pos.sub && caret >= begin && caret <= end {
                                painter.vline(x(caret), at.y..=at.y + LINE_H, Stroke::new(1.5, theme.text));
                            }
                        }
                        viewer.syntax.prepare(doc, &[line.pos.row], &mut viewer.asked);
                        return;
                    }
                    Err(e) => {
                        let mut want = Vec::new();
                        viewer.wait_for_text(e, &mut want);
                        viewer.asked.extend(want);
                    }
                }
            }
        }
        let piece: String = line.text.chars().skip(start).take(columns).collect();
        painter.text(at + vec2(0.0, LINE_H / 2.0), Align2::LEFT_CENTER, piece, font.clone(), theme.text);
    }
}
