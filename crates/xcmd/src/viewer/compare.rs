use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use xcmd_core::view::diff::{self, Diff, Pair};

#[derive(Clone, PartialEq, Eq)]
struct SourceKey {
    file: usize,
    version: u64,
    encoding: Encoding,
    format: Option<FormatKind>,
    len: u64,
}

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
    key: Option<(Mode, [Option<SourceKey>; 2])>,
    job: Option<Job>,
    result: Option<Diff>,
    error: Option<String>,
    rows: Vec<Pair>,
    starts: Vec<u64>,
    projection: Option<(bool, bool, usize)>,
    top: u64,
    hscroll: usize,
    hit: Option<(usize, usize, usize, bool)>,
    widest: usize,
    wheel: f32,
    changed: usize,
    dragging: Option<usize>,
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
        }
    }

    pub fn input(&mut self, left: &mut Viewer, event: &egui::Event) -> Option<Option<Action>> {
        let typing = self.active_viewer(left).find.as_ref().is_some_and(|f| f.typing);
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
        let action = viewer.input(event, true);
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
                    &Look { theme: &Theme::light(), focused: true, in_window: true, attached: None },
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
        assert_eq!(text.iter().filter(|&&s| s == "before.json").count(), 1);
        assert!(!text.contains(&"after.json"));
        assert!(text.contains(&parent_of(a.to_str().unwrap())), "paths use the normal viewer's folder labels");
        assert!(!text.contains(&parent_of(b.to_str().unwrap())));
        let header_id = egui::Id::unique(("xcmd-viewer-header", left.uid));
        assert!(ctx.read_response(header_id.with("close")).is_none());
        assert!(ctx.read_response(header_id.with("pop")).is_none());
        let layout_id = egui::Id::unique(("xcmd-diff-header", left.uid));
        let side_by_side = ctx.read_response(layout_id.with("side-by-side")).unwrap().rect;
        let inline = ctx.read_response(layout_id.with("inline")).unwrap().rect;
        let text_button = ctx.read_response(header_id.with("text")).unwrap().rect;
        let path = ctx.read_response(header_id.with("path")).unwrap().rect;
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
        let text: Vec<_> = switched
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            })
            .collect();
        assert!(text.contains(&"after.json") && text.contains(&parent_of(b.to_str().unwrap())));
        assert!(!text.contains(&"before.json") && !text.contains(&parent_of(a.to_str().unwrap())));
        switched.drop_without_applying_deltas();
        assert_eq!(compare.active, 1);
        assert!(compare.right.enc_button.is_positive(), "encoding uses the active side's ordinary footer button");
        frame(&mut compare, &mut left, &ctx, vec![key(Key::E, Modifiers::NONE)]).drop_without_applying_deltas();
        assert!(compare.right.enc_menu.is_some() && left.enc_menu.is_none());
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
        let key = (left.mode, keys.clone());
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
                Ok(Diff::new(lines))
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

    pub fn show(&mut self, left: &mut Viewer, ui: &mut Ui, theme: &Theme) -> bool {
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
        painter.rect_filled(outer, 0.0, theme.panel);
        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let footer = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        for y in [header.bottom(), footer.top()] {
            painter.hline(outer.left() + 1.0..=outer.right() - 1.0, y, Stroke::new(1.0, theme.border));
        }
        let look = Look { theme, focused: true, in_window: true, attached: None };
        let close = self.header(left, ui, header, &look);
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
        let differences = self.result.as_ref().map(|_| self.changed);
        let viewer = self.active_viewer(left);
        let has_bar = viewer.find.is_some() || viewer.goto.is_some();
        let body = Rect::from_min_max(
            pos2(outer.left() + 1.0, header.bottom() + 1.0),
            pos2(outer.right() - 1.0, footer.top() - 1.0 - if has_bar { FIND_H + 1.0 } else { 0.0 }),
        );
        if left.mode == Mode::Image {
            self.images(left, ui, body, theme);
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
            self.body(left, ui, body, theme);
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
        let file = viewer.shown.as_ref().and_then(|view| match &*view.state() {
            FileState::Open { doc, detected, .. } => Some((doc.encoding(), *detected, doc.len())),
            _ => None,
        });
        let status = file.map_or_else(String::new, |(encoding, detected, len)| {
            if viewer.mode == Mode::Text {
                fmt::size(len)
            } else {
                describe(&detected, encoding, viewer.mode, len, None)
            }
        });
        let changes =
            differences.map_or_else(
                String::new,
                |count| {
                    if count == 0 {
                        "No differences".to_owned()
                    } else {
                        format!("{count} changed rows")
                    }
                },
            );
        viewer.footer(ui, footer, theme, file.map(|f| f.0), file.map(|f| f.1), status, changes);
        viewer.a11y_focus(ui.ctx());
        viewer.just_typed = None;
        viewer.after_alt = false;
        close
    }

    fn header(&mut self, left: &mut Viewer, ui: &mut Ui, header: Rect, look: &Look<'_>) -> bool {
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
        self.active_viewer(left).header_name(ui, header, look, x);
        actions.contains(&Action::Close)
    }

    fn active_viewer<'a>(&'a mut self, left: &'a mut Viewer) -> &'a mut Viewer {
        if self.active == 0 {
            left
        } else {
            &mut self.right
        }
    }

    fn images(&mut self, left: &mut Viewer, ui: &mut Ui, body: Rect, theme: &Theme) {
        let middle = body.center().x;
        for (side, viewer) in [left, &mut self.right].into_iter().enumerate() {
            viewer.focused = side == self.active && ui.input(|i| i.focused);
            let rect = Rect::from_min_max(
                pos2(if side == 0 { body.left() } else { middle }, body.top()),
                pos2(if side == 0 { middle } else { body.right() }, body.bottom()),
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

    fn project(&mut self, wrap: bool, columns: usize) {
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
                .filter_map(|(s, i)| i.map(|i| if wrap { diff.lines[s][i].chars.div_ceil(columns).max(1) as u64 } else { 1 }))
                .max()
                .unwrap_or(1);
            self.starts.push(self.starts.last().copied().unwrap_or(0) + height);
        }
        self.projection = Some(key);
    }

    fn body(&mut self, left: &mut Viewer, ui: &mut Ui, body: Rect, theme: &Theme) {
        let font = FontId::monospace(FONT_SIZE);
        let char_w = ui.fonts_mut(|f| f.layout_no_wrap("0".into(), font.clone(), theme.text)).size().x;
        let gutter = if left.mode == Mode::Hex { 12.0 } else { 3.0 } * char_w;
        let width = (body.width() - BAR_W) / if self.inline { 1.0 } else { 2.0 };
        let columns = ((width - gutter - PAD * 2.0) / char_w).floor().max(1.0) as usize;
        let wrap = left.mode == Mode::Text && left.wrap;
        self.project(wrap, columns);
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
                        viewer.text_ops(doc, wrap.then_some(columns), visible as usize, &mut want);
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
        let track = Rect::from_min_max(pos2(body.right() - BAR_W, body.top()), pos2(body.right(), body.bottom() - BAR_W));
        match left.scrollbar(
            ui,
            track,
            if max_top == 0 { 0.0 } else { self.top as f64 / max_top as f64 },
            visible as f64 / self.starts.last().copied().unwrap_or(1).max(1) as f64,
            theme,
        ) {
            Some(ScrollTo::Fraction(f)) => self.top = (f * max_top as f64).round() as u64,
            Some(ScrollTo::Page(n)) => self.top = self.top.saturating_add_signed(n * visible as i64).min(max_top),
            None => {}
        }
        if !wrap {
            let widest = self.widest;
            let max = widest.saturating_sub(columns);
            self.hscroll = self.hscroll.min(max);
            let track = Rect::from_min_max(pos2(body.left(), body.bottom() - BAR_W), pos2(body.right() - BAR_W, body.bottom()));
            match left.bar(
                ui,
                track,
                if max == 0 { 0.0 } else { self.hscroll as f64 / max as f64 },
                columns as f64 / widest.max(1) as f64,
                theme,
                true,
            ) {
                Some(ScrollTo::Fraction(f)) => self.hscroll = (f * max as f64).round() as usize,
                Some(ScrollTo::Page(n)) => self.hscroll = self.hscroll.saturating_add_signed(n as isize * columns as isize).min(max),
                None => {}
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
                let rect =
                    Rect::from_min_size(pos2(body.left() + if self.inline { 0.0 } else { side as f32 * width }, y), vec2(width, LINE_H));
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
