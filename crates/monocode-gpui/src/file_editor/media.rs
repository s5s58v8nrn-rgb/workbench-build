//! BinaryFileView's image canvas and native video player. No file is executed
//! as HTML; playback is paused when its tab leaves the visible workspace.
use super::*;
use crate::popover::{Anchor, AnchorSlot, Menu, MenuAction, MenuEvent, menu_popover};
use gpui::{
    ClipboardEntry, ClipboardItem, ExternalPaths, ImageSource, MouseButton, Point, RenderImage,
    ScrollHandle, ScrollWheelEvent, canvas, fill, point, size,
};

#[cfg(target_os = "macos")]
#[path = "video.rs"]
mod video;

/// Maximum decoded dimension for media previews; caps single-image memory
/// while staying crisp on 5K Retina displays.
const MEDIA_MAX_SIDE: u32 = 4096;

pub(super) fn prepare_document(doc: Document) -> Result<Document, String> {
    if matches!(&doc, Document::Image { format: "svg", .. }) {
        return Ok(doc);
    }
    let Document::Image {
        bytes,
        format,
        original_size,
        ..
    } = doc
    else {
        return Ok(doc);
    };
    // Use oriented source dimensions for layout, zoom and metadata. Neither
    // the encoded JPEG axes nor the reduced AVIF preview size describe them.
    let (width, height) = monocode_core::composer::probe_image_dimensions(&bytes)
        .map_err(|_| crate::i18n::t("docs.decode_image_failed").to_owned())?;
    #[cfg(target_os = "macos")]
    let bytes = if format == "avif" {
        // Avoid NSImage::TIFFRepresentation()'s uncompressed intermediate.
        monocode_core::composer::decode_avif_to_png(&bytes, MEDIA_MAX_SIDE)
            .map_err(|_| crate::i18n::t("docs.decode_image_failed").to_owned())?
            .0
    } else {
        bytes
    };
    Ok(Document::Image {
        bytes,
        format,
        original_size,
        width,
        height,
    })
}

pub(super) enum MediaEvent {
    Retry,
}
// The frame, not the editor, owns the decode. GPUI retains keyed state across
// cached paints, then releases it when the pane leaves the rendered tree. The
// weak index shares both pending work and finished pixels across windows.
#[derive(Default)]
struct ImageDecodes(std::collections::HashMap<(ImageFormat, u64), gpui::WeakEntity<ImageDecode>>);
impl gpui::Global for ImageDecodes {}

struct ImageDecode {
    /// Kept for cache-key collision checks without retaining the encoded bytes
    /// after decoding completes.
    byte_len: usize,
    pixels: Option<Arc<RenderImage>>,
    _task: Task<()>,
}

impl ImageDecode {
    fn acquire(image: &Arc<Image>, cx: &mut App) -> Entity<Self> {
        let key = (image.format, image.id());
        let byte_len = image.bytes.len();
        if let Some(existing) = cx
            .default_global::<ImageDecodes>()
            .0
            .get(&key)
            .and_then(gpui::WeakEntity::upgrade)
            && existing.read(cx).byte_len == byte_len
        {
            return existing;
        }
        let decode = cx.new(|cx: &mut Context<Self>| {
            let id = cx.entity_id();
            cx.on_release(move |this, cx| {
                // A replacement may already own the same key in this update.
                let index = &mut cx.default_global::<ImageDecodes>().0;
                if index.get(&key).is_some_and(|entry| entry.entity_id() == id) {
                    index.remove(&key);
                }
                if let Some(pixels) = this.pixels.take() {
                    cx.drop_image(pixels, None);
                }
            })
            .detach();
            let renderer = cx.svg_renderer();
            let encoded = image.clone();
            let work = cx.background_executor().spawn(async move {
                let permit = monocode_core::composer::acquire_decode_permit().await;
                if encoded.format == ImageFormat::Svg {
                    return encoded.to_image_data(renderer).ok();
                }
                crate::image_memory::decode_raster(&encoded.bytes, MEDIA_MAX_SIDE, &permit).ok()
            });
            let task = cx.spawn(async move |this, cx| {
                let pixels = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.pixels = pixels;
                    cx.notify();
                });
            });
            Self {
                byte_len,
                pixels: None,
                _task: task,
            }
        });
        cx.default_global::<ImageDecodes>()
            .0
            .insert(key, decode.downgrade());
        decode
    }
}

pub(super) struct MediaPreview {
    path: String,
    image: Option<Arc<Image>>,
    width: u32,
    height: u32,
    size: u64,
    format: String,
    zoom: Option<f32>,
    bounds: AnchorSlot,
    scroll: ScrollHandle,
    pointer: Option<Point<gpui::Pixels>>,
    visible: bool,
    copied: bool,
    modified: Option<std::time::SystemTime>,
    duration: Option<f64>,
    failed: bool,
    menu: Option<(Point<gpui::Pixels>, Entity<Menu>, Subscription)>,
    #[cfg(target_os = "macos")]
    video: Option<video::Video>,
    _poll: Option<Task<()>>,
    _source: Option<Arc<document::TemporaryMedia>>,
}
impl EventEmitter<MediaEvent> for MediaPreview {}
fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.;
    let mut unit = 0;
    let units = ["KB", "MB", "GB"];
    while value >= 1024. && unit < 2 {
        value /= 1024.;
        unit += 1;
    }
    if value < 10. {
        format!("{value:.1} {}", units[unit])
    } else {
        format!("{value:.0} {}", units[unit])
    }
}
impl MediaPreview {
    pub(super) fn image(
        path: String,
        image: Arc<Image>,
        width: u32,
        height: u32,
        bytes: usize,
        format: &str,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            path,
            image: Some(image),
            width,
            height,
            size: bytes as u64,
            format: format.into(),
            zoom: None,
            bounds: Default::default(),
            scroll: Default::default(),
            pointer: None,
            visible: true,
            copied: false,
            modified: None,
            duration: None,
            failed: false,
            menu: None,
            #[cfg(target_os = "macos")]
            video: None,
            _poll: None,
            _source: None,
        }
    }
    pub(super) fn video(
        path: String,
        bytes: u64,
        modified: Option<std::time::SystemTime>,
        source: Option<Arc<document::TemporaryMedia>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            format: PathBuf::from(&path)
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            path: path.clone(),
            image: None,
            width: 0,
            height: 0,
            size: bytes,
            zoom: None,
            bounds: Default::default(),
            scroll: Default::default(),
            pointer: None,
            visible: true,
            copied: false,
            modified,
            duration: None,
            failed: false,
            menu: None,
            #[cfg(target_os = "macos")]
            video: Some(video::Video::new(
                source
                    .as_ref()
                    .map(|source| source.path().to_string_lossy().into_owned())
                    .unwrap_or(path),
            )),
            _poll: None,
            _source: source,
        };
        this.start_video_poll(cx);
        this
    }
    #[cfg(target_os = "macos")]
    fn video_path(&self) -> String {
        self._source
            .as_ref()
            .map(|source| source.path().to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.clone())
    }
    fn start_video_poll(&mut self, cx: &mut Context<Self>) {
        self._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_polling = this.update(cx, |this, cx| {
                    if !this.visible {
                        this._poll = None;
                        return false;
                    }
                    #[cfg(target_os = "macos")]
                    {
                        let Some(video) = &this.video else {
                            this._poll = None;
                            return false;
                        };
                        if let Some((width, height, duration, failed)) = video.metadata() {
                            if this.width != width
                                || this.height != height
                                || this.duration != Some(duration)
                                || this.failed != failed
                            {
                                this.width = width;
                                this.height = height;
                                this.duration = Some(duration);
                                this.failed = failed;
                                cx.notify();
                            }
                            if failed || (width > 0 && duration > 0.) {
                                this._poll = None;
                                return false;
                            }
                        }
                        true
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = cx;
                        this._poll = None;
                        false
                    }
                });
                if !matches!(keep_polling, Ok(true)) {
                    break;
                }
            }
        }));
    }
    pub(super) fn same_video(&self, size: u64, modified: Option<std::time::SystemTime>) -> bool {
        self.image.is_none() && self.size == size && self.modified == modified
    }
    pub(super) fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            // Stop the 250ms metadata poll and release the native player while
            // the tab is hidden; `render` recreates it on return.
            self._poll = None;
            #[cfg(target_os = "macos")]
            {
                self.video = None;
            }
        }
    }
    fn scale(&self) -> f32 {
        self.zoom.unwrap_or_else(|| {
            self.bounds.get().map_or(1., |b| {
                ((b.size.width.as_f32() - 32.) / self.width.max(1) as f32)
                    .min((b.size.height.as_f32() - 32.) / self.height.max(1) as f32)
                    .clamp(0.001, 1.)
            })
        })
    }
    fn zoom_at(
        &mut self,
        value: Option<f32>,
        anchor: Option<Point<gpui::Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let old_scale = self.scale();
        let old_offset = self.scroll.offset();
        let previous = self.zoom;
        self.zoom = value.map(|v| v.clamp(0.1, 16.));
        if let Some(bounds) = self.bounds.get() {
            let pointer = anchor.unwrap_or(bounds.center());
            let position = |scale: f32| {
                point(
                    bounds.left()
                        + px(16.
                            + ((bounds.size.width.as_f32() - 32. - self.width as f32 * scale)
                                / 2.)
                                .max(0.)),
                    bounds.top()
                        + px(16.
                            + ((bounds.size.height.as_f32() - 32. - self.height as f32 * scale)
                                / 2.)
                                .max(0.)),
                )
            };
            let local = pointer - position(old_scale) - old_offset;
            let new_scale = self.scale();
            let offset = pointer - position(new_scale) - local * (new_scale / old_scale);
            self.scroll.set_offset(if value.is_none() {
                point(px(0.), px(0.))
            } else {
                point(offset.x.min(px(0.)), offset.y.min(px(0.)))
            });
        }
        if previous != self.zoom {
            cx.notify();
        }
    }
    fn copy_original(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![PathBuf::from(&self.path)].into(),
            ))],
        });
        self.menu = None;
        self.copied = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn image_menu(&mut self, at: Point<gpui::Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let menu = cx.new(|cx| {
            Menu::new(
                crate::i18n::t("docs.image_actions"),
                vec![MenuAction::new("copy", crate::i18n::t("docs.copy_original_menu")).into()],
                window,
                cx,
            )
        });
        let sub = cx.subscribe(&menu, |this, _, event: &MenuEvent, cx| {
            if matches!(event, MenuEvent::Picked(..)) {
                this.copy_original(cx);
            }
            this.menu = None;
            cx.notify();
        });
        self.menu = Some((at, menu, sub));
    }
    pub(super) fn zoom_key(&mut self, e: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if self.image.is_none()
            || (!e.keystroke.modifiers.platform && !e.keystroke.modifiers.control)
        {
            return;
        }
        match e.keystroke.key.as_str() {
            "+" | "=" => self.zoom_at(Some(self.scale() * 1.5), self.pointer, cx),
            "-" => self.zoom_at(Some(self.scale() / 1.5), self.pointer, cx),
            "0" => self.zoom_at(None, None, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
    fn wheel(&mut self, e: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        if e.modifiers.control || e.modifiers.platform {
            let delta = e.delta.pixel_delta(px(16.)).y.as_f32();
            self.zoom_at(
                Some(self.scale() * (-delta * 0.01).exp()),
                Some(e.position),
                cx,
            );
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }
}
impl gpui::Render for MediaPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_image = self.image.is_some();
        #[cfg(target_os = "macos")]
        if self.image.is_none() && self.visible && !self.failed {
            if self.video.is_none() {
                self.video = Some(video::Video::new(self.video_path()));
            }
            if self._poll.is_none() && (self.width == 0 || self.duration.is_none()) {
                self.start_video_poll(cx);
            }
        }
        #[cfg(target_os = "macos")]
        if self.failed
            && let Some(video) = &self.video
        {
            video.hide();
        }
        #[cfg(target_os = "macos")]
        if !window.is_window_active()
            && let Some(video) = &self.video
        {
            video.pause();
        }
        let body = if let Some(image) = &self.image {
            let lease = window.use_keyed_state(("media-decode", cx.entity_id()), cx, |_, cx| {
                let decode = ImageDecode::acquire(image, cx);
                let watch = cx.observe(&decode, |_, _, cx| cx.notify());
                (decode, watch)
            });
            let source = match &lease.read(cx).0.read(cx).pixels {
                Some(decoded) => ImageSource::Render(decoded.clone()),
                None => ImageSource::Custom(Arc::new(|_, _| None)),
            };
            let bounds = self.bounds.clone();
            let viewport_scroll = self.scroll.clone();
            let entity = cx.entity().downgrade();
            let scale = self.scale();
            let view_size = self
                .bounds
                .get()
                .map(|b| b.size)
                .unwrap_or(size(px(400.), px(300.)));
            div()
                .id("media-image-viewport")
                .relative()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_scroll()
                .track_scroll(&self.scroll)
                .on_scroll_wheel(cx.listener(Self::wheel))
                .on_pinch(cx.listener(|this, e: &gpui::PinchEvent, _, cx| {
                    this.zoom_at(Some(this.scale() * (1. + e.delta)), Some(e.position), cx);
                    cx.stop_propagation();
                }))
                .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _, _| {
                    this.pointer = Some(e.position)
                }))
                .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, _, cx| {
                    if !e.keystroke.modifiers.platform && !e.keystroke.modifiers.control {
                        return;
                    }
                    match e.keystroke.key.as_str() {
                        "+" | "=" => this.zoom_at(Some(this.scale() * 1.5), this.pointer, cx),
                        "-" => this.zoom_at(Some(this.scale() / 1.5), this.pointer, cx),
                        "0" => this.zoom_at(None, None, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, w, cx| {
                            let b = viewport_scroll.bounds();
                            if bounds.get() != Some(b) {
                                bounds.set(Some(b));
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            }
                            if b.size.width > px(0.) && b.size.height > px(0.) {
                                w.paint_quad(fill(
                                    b,
                                    gpui::checkerboard(
                                        gpui::rgba(0x8080801a),
                                        8. * w.scale_factor(),
                                    ),
                                ));
                            }
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                .child(
                    div()
                        .p_4()
                        .w(px(
                            (self.width as f32 * scale + 32.).max(view_size.width.as_f32())
                        ))
                        .h(px(
                            (self.height as f32 * scale + 32.).max(view_size.height.as_f32())
                        ))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(source)
                                .w(px(self.width.max(1) as f32 * scale))
                                .h(px(self.height.max(1) as f32 * scale))
                                .object_fit(ObjectFit::Contain)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, e: &gpui::MouseDownEvent, _, cx| {
                                        this.zoom_at(
                                            if this.zoom.is_none() { Some(1.) } else { None },
                                            Some(e.position),
                                            cx,
                                        );
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(|this, e: &gpui::MouseDownEvent, w, cx| {
                                        this.image_menu(e.position, w, cx)
                                    }),
                                ),
                        ),
                )
                .into_any_element()
        } else if self.failed {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .text_size(px(12.))
                .text_color(content(0.5))
                .child(crate::i18n::t("docs.video_failed"))
                .child(crate::i18n::t("docs.video_unsupported"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("retry-video")
                                .role(Role::Button)
                                .aria_label(crate::i18n::t("common.retry"))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(content(0.1))
                                .child(crate::i18n::t("common.retry"))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(MediaEvent::Retry))),
                        )
                        .child(
                            div()
                                .id("open-video-externally")
                                .role(Role::Button)
                                .aria_label(crate::i18n::t("docs.open_externally"))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(content(0.1))
                                .child(crate::i18n::t("docs.open_externally"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    crate::file_editor::open_path_with_default_app(
                                        &this.path, "", cx,
                                    );
                                })),
                        )
                        .child(
                            div()
                                .id("reveal-video")
                                .role(Role::Button)
                                .aria_label(crate::i18n::t("docs.reveal"))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(content(0.1))
                                .child(crate::i18n::t("docs.reveal"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let path = PathBuf::from(&this.path);
                                    cx.background_executor()
                                        .spawn(async move {
                                            let _ = monocode_core::files::reveal_path(&path);
                                        })
                                        .detach();
                                })),
                        )
                        .child(
                            div()
                                .id("copy-video-path")
                                .role(Role::Button)
                                .aria_label(crate::i18n::t("docs.copy_path"))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(content(0.1))
                                .child(crate::i18n::t("docs.copy_path"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        this.path.clone(),
                                    ))
                                })),
                        ),
                )
                .into_any_element()
        } else {
            #[cfg(target_os = "macos")]
            {
                self.video
                    .as_ref()
                    .map(|v| v.element())
                    .unwrap_or_else(|| div().into_any_element())
            }
            #[cfg(not(target_os = "macos"))]
            {
                div()
                    .flex_1()
                    .child(crate::i18n::t("docs.video_platform"))
                    .into_any_element()
            }
        };
        let footer = div()
            .h(px(32.))
            .px_3()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_3()
            .border_t_1()
            .border_color(stroke())
            .text_size(px(11.))
            .text_color(content(0.5))
            .child(if self.width > 0 {
                format!("{} × {}", self.width, self.height)
            } else {
                "—".into()
            })
            .when_some(
                self.duration.filter(|d| d.is_finite() && *d >= 0.),
                |d, duration| {
                    d.child(format!(
                        "{}:{:02}",
                        duration as u64 / 60,
                        duration as u64 % 60
                    ))
                },
            )
            .child(file_size(self.size))
            .child(self.format.to_uppercase())
            .child(div().flex_1())
            .when(is_image, |d| {
                d.when(cfg!(target_os = "macos"), |d| {
                    d.child(
                        icon_action(
                            "copy-original-image",
                            if self.copied {
                                crate::i18n::t("docs.copied")
                            } else {
                                crate::i18n::t("docs.copy_original")
                            },
                            if self.copied { "check" } else { "copy" },
                            true,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.copy_original(cx))),
                    )
                })
                .child(
                    icon_action(
                        "image-zoom-out",
                        crate::i18n::t("docs.zoom_out"),
                        "minus",
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom_at(Some(this.scale() / 1.5), None, cx)
                    })),
                )
                .child(
                    div()
                        .id("image-fit")
                        .role(Role::Button)
                        .aria_label(crate::i18n::t("docs.fit_window"))
                        .w(px(44.))
                        .text_center()
                        .child(self.zoom.map_or(crate::i18n::t("docs.fit").into(), |z| {
                            format!("{:.0}%", z * 100.)
                        }))
                        .on_click(cx.listener(|this, _, _, cx| this.zoom_at(None, None, cx))),
                )
                .child(
                    icon_action(
                        "image-zoom-in",
                        crate::i18n::t("docs.zoom_in"),
                        "plus",
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom_at(Some(this.scale() * 1.5), None, cx)
                    })),
                )
            });
        div()
            .relative()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body)
            .child(footer)
            .children(
                self.menu
                    .as_ref()
                    .map(|(at, menu, _)| menu_popover(menu, Anchor::Point(*at), cx).gap(0.)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, TestAppContext, WindowBounds, WindowOptions};
    struct Pane {
        preview: Entity<MediaPreview>,
        shown: bool,
    }
    impl gpui::Render for Pane {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .when(self.shown, |d| d.child(self.preview.clone()))
        }
    }

    #[gpui::test]
    fn only_rendered_panes_own_the_shared_decode(cx: &mut TestAppContext) {
        let open = |cx: &mut App| {
            cx.open_window(Default::default(), |_, cx| {
                let image = Image::from_bytes(
                    ImageFormat::Png,
                    include_bytes!("../../assets/monocode.png").to_vec(),
                );
                let preview = cx.new(|cx| {
                    MediaPreview::image("a.png".into(), Arc::new(image), 800, 400, 1024, "png", cx)
                });
                cx.new(|_| Pane {
                    preview,
                    shown: false,
                })
            })
            .unwrap()
        };
        let first = cx.update(open);
        let second = cx.update(open);
        cx.run_until_parked();
        cx.update(|cx| assert!(cx.default_global::<ImageDecodes>().0.is_empty()));
        let show = |window: gpui::WindowHandle<Pane>, shown, cx: &mut TestAppContext| {
            window
                .update(cx, |pane, _, cx| {
                    pane.shown = shown;
                    cx.notify();
                })
                .unwrap();
            cx.run_until_parked();
            // The test platform draws last inside an update, so what that
            // frame let go of is released by the next one. A real frame is
            // its own update and releases before it ends.
            cx.update(|_| {});
        };
        show(first, true, cx);
        let pixels = cx.update(|cx| {
            let index = &cx.global::<ImageDecodes>().0;
            let decode = index.values().next().unwrap().upgrade().unwrap();
            Arc::downgrade(decode.read(cx).pixels.as_ref().unwrap())
        });
        show(second, true, cx);
        cx.update(|cx| {
            let index = &cx.global::<ImageDecodes>().0;
            assert_eq!(index.len(), 1);
            let decode = index.values().next().unwrap().upgrade().unwrap();
            assert!(Arc::ptr_eq(
                decode.read(cx).pixels.as_ref().unwrap(),
                &pixels.upgrade().unwrap()
            ));
        });
        first
            .update(cx, |pane, _, cx| {
                pane.preview.update(cx, |view, _| view.zoom = Some(2.));
            })
            .unwrap();
        show(first, false, cx);
        let rendered = pixels.upgrade().unwrap();
        second
            .update(cx, |_, window, _| {
                assert!(window.has_image_atlas_entry(&rendered));
            })
            .unwrap();
        show(second, false, cx);
        for window in [first, second] {
            window
                .update(cx, |_, window, _| {
                    assert!(!window.has_image_atlas_entry(&rendered));
                })
                .unwrap();
        }
        drop(rendered);
        assert!(pixels.upgrade().is_none());
        cx.update(|cx| assert!(cx.global::<ImageDecodes>().0.is_empty()));
        show(first, true, cx);
        first
            .update(cx, |pane, _, cx| {
                assert_eq!(pane.preview.read(cx).zoom, Some(2.));
                assert_eq!(cx.global::<ImageDecodes>().0.len(), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn pending_decode_has_no_owner_after_its_last_lease_drops(cx: &mut TestAppContext) {
        let image = Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../assets/monocode.png").to_vec(),
        ));
        let (weak, shared) = cx.update(|cx| {
            let first = ImageDecode::acquire(&image, cx);
            let second = ImageDecode::acquire(&image, cx);
            assert_eq!(first.entity_id(), second.entity_id());
            assert!(first.read(cx).pixels.is_none());
            (first.downgrade(), Arc::downgrade(&image))
        });
        drop(image);
        cx.run_until_parked();
        assert!(weak.upgrade().is_none());
        assert!(shared.upgrade().is_none());
        cx.update(|cx| assert!(cx.global::<ImageDecodes>().0.is_empty()));
    }

    #[gpui::test]
    fn image_zoom_clamps_preserves_the_pointer_and_fits_after_panning(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        MediaPreview::image(
                            "/tmp/image.png".into(),
                            Arc::new(Image::from_bytes(
                                ImageFormat::Png,
                                include_bytes!("../../assets/monocode.png").to_vec(),
                            )),
                            800,
                            400,
                            1024,
                            "png",
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                let bounds = m.bounds.get().unwrap();
                let old_scale = m.scale();
                let anchor = bounds.center();
                m.zoom_at(Some(old_scale * 2.), Some(anchor), cx);
                assert!(m.scroll.offset().x < px(0.));
                m.zoom_at(Some(100.), None, cx);
                assert_eq!(m.zoom, Some(16.));
                m.zoom_at(Some(0.001), None, cx);
                assert_eq!(m.zoom, Some(0.1));
                m.zoom_at(None, None, cx);
                assert_eq!(m.zoom, None);
                assert_eq!(m.scroll.offset(), point(px(0.), px(0.)));
                assert!((m.scale() - old_scale).abs() < 0.001);
            })
            .unwrap();
        assert_eq!(file_size(1024), "1.0 KB");
        assert_eq!(file_size(24 * 1024), "24 KB");
    }

    #[test]
    fn editor_layout_uses_oriented_photo_dimensions() {
        use image::ImageEncoder as _;
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut bytes);
        // Little-endian TIFF IFD with EXIF Orientation = 6 (90 degrees CW).
        encoder
            .set_exif_metadata(vec![
                73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
            ])
            .unwrap();
        encoder.encode_image(&image::RgbImage::new(40, 20)).unwrap();
        let doc = prepare_document(Document::Image {
            original_size: bytes.len(),
            bytes,
            format: "jpeg",
            width: 40,
            height: 20,
        })
        .unwrap();
        assert!(matches!(
            doc,
            Document::Image {
                width: 20,
                height: 40,
                ..
            }
        ));
    }

    #[gpui::test]
    fn checkerboard_uses_single_quad_and_decode_releases_encoded_bytes(cx: &mut TestAppContext) {
        let image = Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../assets/monocode.png").to_vec(),
        ));
        let encoded_weak = Arc::downgrade(&image);
        let decode = cx.update(|cx| ImageDecode::acquire(&image, cx));
        drop(image);
        cx.run_until_parked();
        // Once decoded, `ImageDecode` keeps the RenderImage but drops its
        // strong reference to the original encoded bytes.
        cx.update(|cx| {
            assert!(decode.read(cx).pixels.is_some());
            assert!(encoded_weak.upgrade().is_none());
        });
        drop(decode);

        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(900.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        MediaPreview::image(
                            "/tmp/checker.png".into(),
                            Arc::new(Image::from_bytes(
                                ImageFormat::Png,
                                include_bytes!("../../assets/monocode.png").to_vec(),
                            )),
                            800,
                            600,
                            1024,
                            "png",
                            cx,
                        )
                    })
                },
            )
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        window
            .update(cx, |_, w, _| {
                let checkerboards = w
                    .painted_quads()
                    .into_iter()
                    .filter(|q| {
                        q.background
                            == gpui::checkerboard(gpui::rgba(0x8080801a), 8. * w.scale_factor())
                    })
                    .count();
                assert_eq!(checkerboards, 1);
                assert!(
                    w.painted_quads().len() <= 16,
                    "1200x900 media preview must not emit thousands of checkerboard quads: {}",
                    w.painted_quads().len()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn hidden_video_stops_polling_and_releases_player(cx: &mut TestAppContext) {
        let preview = cx.update(|cx| {
            cx.new(|cx| MediaPreview::video("/tmp/sample.mp4".into(), 1024, None, None, cx))
        });
        preview.read_with(cx, |view, _| {
            assert!(view._poll.is_some());
            #[cfg(target_os = "macos")]
            assert!(view.video.is_some());
        });
        preview.update(cx, |view, _| view.set_visible(false));
        preview.read_with(cx, |view, _| {
            assert!(view._poll.is_none());
            #[cfg(target_os = "macos")]
            assert!(view.video.is_none());
        });
    }
}
