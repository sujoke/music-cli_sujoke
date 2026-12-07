#[path = "terminal_probe.rs"]
mod probe;

use crate::core::art::CoverTexture;
use crate::core::types::{CoverMode, GlyphPalette, PlayerView, SourceTab};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use image::{ImageEncoder, RgbaImage};
use ratatui::layout::Rect;
use std::collections::HashMap;
use std::f32::consts::TAU;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use probe::probe;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphicsProtocol {
    Kitty,
    Sixel,
    ITerm2,
    #[default]
    None,
}

impl GraphicsProtocol {
    fn cycle_frames(self) -> u8 {
        if self == Self::Kitty { 96 } else { 72 }
    }

    fn phase(self, angle: f32) -> u8 {
        let frames = self.cycle_frames();
        (angle.rem_euclid(TAU) * f32::from(frames) / TAU).round() as u8 % frames
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TerminalCaps {
    protocol: GraphicsProtocol,
    cell: Option<(u16, u16)>,
    background: [u8; 3],
    reason: &'static str,
}

impl Default for TerminalCaps {
    fn default() -> Self {
        Self::unavailable("возможности терминала не определены", [0; 3])
    }
}

impl TerminalCaps {
    #[cfg(test)]
    pub(crate) fn sixel_for_test() -> Self {
        Self {
            protocol: GraphicsProtocol::Sixel,
            cell: Some((8, 17)),
            background: [0; 3],
            reason: "",
        }
    }

    fn unavailable(reason: &'static str, background: [u8; 3]) -> Self {
        Self {
            protocol: GraphicsProtocol::None,
            cell: None,
            background,
            reason,
        }
    }

    pub fn protocol(self) -> GraphicsProtocol {
        self.protocol
    }

    pub fn cell_size(self) -> Option<(u16, u16)> {
        self.cell
    }

    pub fn background(self) -> [u8; 3] {
        self.background
    }

    pub fn effective(self, palette: GlyphPalette) -> GlyphPalette {
        if palette == GlyphPalette::Pixel && self.protocol == GraphicsProtocol::None {
            GlyphPalette::HalfBlock
        } else {
            palette
        }
    }

    pub fn description(self) -> String {
        match self.protocol {
            GraphicsProtocol::Kitty => "Графика · Kitty".into(),
            GraphicsProtocol::Sixel => "Графика · Sixel".into(),
            GraphicsProtocol::ITerm2 => "Графика · iTerm2".into(),
            GraphicsProtocol::None => format!("Графика · Pixel · {}", self.reason),
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Surface {
    Cover,
    Compact,
    HandLeft,
    HandRight,
    Card(usize, usize),
}

pub enum RasterSource {
    Cover(Arc<CoverTexture>),
    Thumbnail(Arc<RgbaImage>),
}

pub struct PlacementRequest {
    pub surface: Surface,
    pub rect: Rect,
    pub texture_key: u64,
    pub source: RasterSource,
    pub mode: CoverMode,
    pub angle: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RasterKey {
    texture: u64,
    size: (u32, u32),
    mode: CoverMode,
    phase: u8,
}

impl RasterKey {
    fn cycle(self) -> Self {
        Self { phase: 0, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImagePlacement {
    id: u32,
    rect: Rect,
    serial: u64,
}

struct Job {
    surface: Surface,
    serial: u64,
    epoch: u64,
    key: RasterKey,
    source: RasterSource,
    protocol: GraphicsProtocol,
    background: [u8; 3],
}

struct Ready {
    serial: u64,
    key: RasterKey,
    data: Vec<u8>,
}

struct Encoded {
    surface: Surface,
    serial: u64,
    ready: Option<Ready>,
}

impl Job {
    fn encode(self) -> Encoded {
        let (width, height) = self.key.size;
        let image = match self.source {
            RasterSource::Cover(texture) => texture.raster(
                width,
                height,
                self.key.mode,
                f32::from(self.key.phase) * TAU / f32::from(self.protocol.cycle_frames()),
            ),
            RasterSource::Thumbnail(image) if self.protocol == GraphicsProtocol::Sixel => {
                image::imageops::resize(
                    &*image,
                    width,
                    height,
                    image::imageops::FilterType::Triangle,
                )
            }
            RasterSource::Thumbnail(image) => (*image).clone(),
        };
        let ready = encode(self.protocol, image, self.key.mode, self.background)
            .ok()
            .map(|data| Ready {
                serial: self.serial,
                key: self.key,
                data,
            });
        Encoded {
            surface: self.surface,
            serial: self.serial,
            ready,
        }
    }
}

#[derive(Default)]
struct SurfaceState {
    ready: Option<Arc<Ready>>,
    cycle: Option<RasterKey>,
    frames: HashMap<u8, Arc<Ready>>,
    pending: Option<(u64, RasterKey)>,
    last_submit: Option<Instant>,
    last_used: u64,
    retry: Option<Instant>,
}

impl SurfaceState {
    fn cached_bytes(&self) -> usize {
        let displayed = self.ready.as_ref().filter(|ready| {
            self.frames
                .get(&ready.key.phase)
                .is_none_or(|frame| !Arc::ptr_eq(frame, ready))
        });
        self.frames
            .values()
            .map(|frame| frame.data.len())
            .sum::<usize>()
            + displayed.map_or(0, |ready| ready.data.len())
    }
}

const CACHE_BYTES: usize = 24 * 1024 * 1024;

struct Encoder {
    covers: Sender<Job>,
    cards: Sender<Job>,
    results: Receiver<Encoded>,
    epoch: Arc<AtomicU64>,
}

impl Encoder {
    fn new() -> Self {
        let (covers, priority) = bounded(2);
        let (cards, gallery) = bounded(32);
        let (done, results) = unbounded();
        let epoch = Arc::new(AtomicU64::new(0));
        let current = Arc::clone(&epoch);
        std::thread::Builder::new()
            .name("terminal-raster".into())
            .spawn(move || {
                loop {
                    let job: Job = crossbeam_channel::select_biased! {
                        recv(priority) -> job => match job { Ok(job) => job, Err(_) => break },
                        recv(gallery) -> job => match job { Ok(job) => job, Err(_) => break },
                    };
                    if current.load(Ordering::Relaxed) == job.epoch
                        && done.send(job.encode()).is_err()
                    {
                        break;
                    }
                }
            })
            .expect("terminal raster worker");
        Self {
            covers,
            cards,
            results,
            epoch,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrameContext {
    pub area: Rect,
    pub tab: SourceTab,
    pub view: PlayerView,
    pub ytm: bool,
    pub palette: GlyphPalette,
}

#[derive(Default)]
pub struct GraphicsManager {
    caps: TerminalCaps,
    encoder: Option<Encoder>,
    context: Option<FrameContext>,
    surfaces: HashMap<Surface, SurfaceState>,
    wanted: HashMap<Surface, ImagePlacement>,
    active: HashMap<Surface, ImagePlacement>,
    serial: u64,
    image_id: u32,
    frame: u64,
    enabled: bool,
    invalidated: bool,
}

impl GraphicsManager {
    pub fn set_caps(&mut self, caps: TerminalCaps) {
        self.caps = caps;
    }

    pub fn caps(&self) -> TerminalCaps {
        self.caps
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn invalidate(&mut self) {
        self.invalidated = true;
        self.wanted.clear();
        self.surfaces.clear();
        if let Some(encoder) = &self.encoder {
            encoder.epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn resize(&mut self) {
        self.invalidate();
        if let Some(cell) = probe::platform_geometry().fallback {
            self.caps.cell = Some(cell);
        }
    }

    pub fn begin_frame(&mut self, context: FrameContext, modal: bool) {
        if self
            .context
            .replace(context)
            .is_some_and(|previous| previous != context)
        {
            self.invalidate();
        }
        self.enabled = !modal && self.caps.effective(context.palette) == GlyphPalette::Pixel;
        self.wanted.clear();
        self.frame += 1;
        if let Some(encoder) = &self.encoder {
            while let Ok(result) = encoder.results.try_recv() {
                let Some(state) = self.surfaces.get_mut(&result.surface) else {
                    continue;
                };
                let Some((serial, key)) = state.pending else {
                    continue;
                };
                if serial != result.serial {
                    continue;
                }
                state.pending = None;
                if state.cycle != Some(key.cycle()) {
                    continue;
                }
                if let Some(ready) = result.ready {
                    let ready = Arc::new(ready);
                    if key.mode != CoverMode::StaticGlow {
                        state.frames.insert(key.phase, Arc::clone(&ready));
                    }
                    state.ready = Some(ready);
                } else {
                    // Encoding errors can be retried without dropping the displayed frame.
                    state.retry = Some(Instant::now() + Duration::from_secs(2));
                }
            }
        }
        self.trim_cache();
    }

    fn trim_cache(&mut self) {
        let mut bytes = self
            .surfaces
            .values()
            .map(SurfaceState::cached_bytes)
            .sum::<usize>();
        while self.surfaces.len() > 96 || bytes > CACHE_BYTES {
            let oldest = self
                .surfaces
                .iter()
                .filter(|(_, state)| state.last_used + 1 < self.frame && state.pending.is_none())
                .min_by_key(|(_, state)| state.last_used)
                .map(|(surface, _)| *surface);
            if let Some(oldest) = oldest {
                bytes -= self.surfaces.remove(&oldest).unwrap().cached_bytes();
                continue;
            }
            let oldest_frame = self
                .surfaces
                .iter()
                .flat_map(|(surface, state)| {
                    state.frames.iter().filter_map(move |(phase, frame)| {
                        let displayed = state
                            .ready
                            .as_ref()
                            .is_some_and(|ready| Arc::ptr_eq(ready, frame));
                        (!displayed).then_some((frame.serial, *surface, *phase))
                    })
                })
                .min_by_key(|(serial, _, _)| *serial);
            let Some((_, surface, phase)) = oldest_frame else {
                break;
            };
            let evicted = self
                .surfaces
                .get_mut(&surface)
                .unwrap()
                .frames
                .remove(&phase)
                .unwrap();
            bytes -= evicted.data.len();
        }
    }

    fn interval(&self) -> Duration {
        Duration::from_millis(if self.caps.protocol == GraphicsProtocol::Kitty {
            42
        } else {
            58
        })
    }

    /// Returns true only when the caller can leave the rectangle blank.
    pub fn request(&mut self, request: PlacementRequest) -> bool {
        if !self.enabled || request.rect.is_empty() {
            return false;
        }
        let Some((cell_width, cell_height)) = self.caps.cell else {
            return false;
        };
        let protocol = self.caps.protocol;
        let width = u32::from(request.rect.width) * u32::from(cell_width);
        let height = u32::from(request.rect.height) * u32::from(cell_height);
        let size = if protocol == GraphicsProtocol::Sixel {
            if height < 6 {
                return false;
            }
            // A terminal paints Sixel bands in groups of six pixels.
            (width, sixel_height(height))
        } else if width.max(height) > 400 {
            (
                (width * 400 / width.max(height)).max(1),
                (height * 400 / width.max(height)).max(1),
            )
        } else {
            (width, height)
        };
        let animated = request.mode != CoverMode::StaticGlow;
        if size.0.saturating_mul(size.1) > 1_500_000
            && !(animated && protocol == GraphicsProtocol::Sixel)
        {
            return false;
        }
        let key = RasterKey {
            texture: request.texture_key,
            size,
            mode: request.mode,
            phase: if animated {
                protocol.phase(request.angle)
            } else {
                0
            },
        };
        let interval = self.interval();
        let now = Instant::now();
        let state = self.surfaces.entry(request.surface).or_default();
        state.last_used = self.frame;
        let cycle = key.cycle();
        if state.cycle != Some(cycle) {
            state.cycle = Some(cycle);
            state.frames.clear();
            state.last_submit = None;
            state.retry = None;
        }
        if let Some(cached) = state.frames.get(&key.phase) {
            state.ready = Some(Arc::clone(cached));
        } else if state.pending.is_none()
            && state.retry.is_none_or(|retry| now >= retry)
            && state.ready.as_ref().is_none_or(|ready| ready.key != key)
            && (!animated
                || state
                    .last_submit
                    .is_none_or(|last| now.duration_since(last) >= interval))
        {
            let encoder = self.encoder.get_or_insert_with(Encoder::new);
            self.serial += 1;
            let serial = self.serial;
            let job = Job {
                surface: request.surface,
                serial,
                epoch: encoder.epoch.load(Ordering::Relaxed),
                key,
                source: request.source,
                protocol,
                background: self.caps.background(),
            };
            let queue = if matches!(request.surface, Surface::Card(..)) {
                &encoder.cards
            } else {
                &encoder.covers
            };
            if queue.try_send(job).is_ok() {
                state.pending = Some((serial, key));
                state.last_submit = Some(now);
            }
        }
        let Some(ready) = &state.ready else {
            return false;
        };
        let previous = self.active.get(&request.surface);
        let same_cycle = ready.key.cycle() == cycle;
        let cover_transition = matches!(request.surface, Surface::Cover | Surface::Compact)
            && previous.is_some_and(|p| p.rect == request.rect);
        if ready.key.size != key.size || !(same_cycle || cover_transition) {
            return false;
        }
        let id = previous
            .or_else(|| self.wanted.get(&request.surface))
            .map_or_else(
                || {
                    self.image_id = self.image_id.wrapping_add(1).max(1);
                    self.image_id
                },
                |placement| placement.id,
            );
        self.wanted.insert(
            request.surface,
            ImagePlacement {
                id,
                rect: request.rect,
                serial: ready.serial,
            },
        );
        true
    }

    fn requires_clear(&self) -> bool {
        matches!(
            self.caps.protocol,
            GraphicsProtocol::Sixel | GraphicsProtocol::ITerm2
        ) && !self.active.is_empty()
            && (self.invalidated
                || self.active.iter().any(|(surface, placement)| {
                    self.wanted
                        .get(surface)
                        .is_none_or(|next| next.rect != placement.rect)
                }))
    }

    /// On terminals without image deletion, clear and draw the text buffer again
    /// when a placement leaves its old rectangle.
    pub fn prepare_output(&mut self, mut writer: impl Write) -> io::Result<bool> {
        let clear = self.requires_clear();
        if self.caps.protocol == GraphicsProtocol::Kitty {
            if self.invalidated && !self.active.is_empty() {
                writer.write_all(KITTY_DELETE_ALL)?;
                self.active.clear();
            } else {
                for (surface, previous) in &self.active {
                    if self
                        .wanted
                        .get(surface)
                        .is_none_or(|next| next.id != previous.id || next.rect != previous.rect)
                    {
                        kitty_delete(&mut writer, previous.id)?;
                    }
                }
                self.active
                    .retain(|surface, previous| self.wanted.get(surface) == Some(previous));
            }
        } else if clear {
            self.active.clear();
        }
        self.invalidated = false;
        Ok(clear)
    }

    pub fn present(&mut self, mut writer: impl Write) -> io::Result<()> {
        let mut changed = self
            .wanted
            .iter()
            .filter(|(surface, next)| self.active.get(surface) != Some(*next))
            .peekable();
        if changed.peek().is_none() {
            return writer.flush();
        }
        writer.write_all(b"\x1b7")?;
        for (surface, placement) in changed {
            let rect = placement.rect;
            let ready = self.surfaces[surface]
                .ready
                .as_ref()
                .expect("ready placement");
            write!(writer, "\x1b[{};{}H", rect.y + 1, rect.x + 1)?;
            match self.caps.protocol {
                GraphicsProtocol::Kitty => kitty(&mut writer, placement.id, rect, &ready.data)?,
                GraphicsProtocol::Sixel => writer.write_all(&ready.data)?,
                GraphicsProtocol::ITerm2 => iterm(&mut writer, rect, &ready.data)?,
                GraphicsProtocol::None => {}
            }
        }
        writer.write_all(b"\x1b8")?;
        writer.flush()?;
        self.active.clone_from(&self.wanted);
        Ok(())
    }

    pub fn cleanup(&mut self, mut writer: impl Write) -> io::Result<()> {
        self.invalidate();
        if self.prepare_output(&mut writer)? {
            writer.write_all(b"\x1b[2J")?;
        }
        writer.flush()
    }
}

pub fn erase_all(protocol: GraphicsProtocol, mut writer: impl Write) -> io::Result<()> {
    match protocol {
        GraphicsProtocol::Kitty => writer.write_all(KITTY_DELETE_ALL)?,
        GraphicsProtocol::Sixel | GraphicsProtocol::ITerm2 => writer.write_all(b"\x1b[2J")?,
        GraphicsProtocol::None => {}
    }
    writer.flush()
}

const KITTY_DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

fn kitty_delete(mut writer: impl Write, id: u32) -> io::Result<()> {
    // Lowercase removes the placement. Uppercase also releases its image data.
    write!(
        writer,
        "\x1b_Ga=d,d=i,i={id},q=2\x1b\\\x1b_Ga=d,d=I,i={id},q=2\x1b\\"
    )
}

fn kitty(mut writer: impl Write, id: u32, rect: Rect, data: &[u8]) -> io::Result<()> {
    let chunks = data.chunks(4096);
    let count = chunks.len();
    for (index, chunk) in chunks.enumerate() {
        let more = u8::from(index + 1 < count);
        if index == 0 {
            write!(
                writer,
                "\x1b_Ga=T,f=100,i={id},p={id},c={},r={},q=2,C=1,m={more};",
                rect.width, rect.height
            )?;
        } else {
            write!(writer, "\x1b_Gm={more};")?;
        }
        writer.write_all(chunk)?;
        writer.write_all(b"\x1b\\")?;
    }
    Ok(())
}

fn iterm(mut writer: impl Write, rect: Rect, data: &[u8]) -> io::Result<()> {
    write!(
        writer,
        "\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=0:",
        rect.width, rect.height
    )?;
    writer.write_all(data)?;
    writer.write_all(b"\x07")
}

fn sixel_height(height: u32) -> u32 {
    (height / 6) * 6
}

fn composite_background(image: &mut RgbaImage, background: [u8; 3]) {
    let background = background.map(u16::from);
    for pixel in image.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        if alpha < 255 {
            for (channel, background) in pixel.0[..3].iter_mut().zip(background) {
                *channel =
                    ((u16::from(*channel) * alpha + background * (255 - alpha) + 127) / 255) as u8;
            }
            pixel[3] = 255;
        }
    }
}

fn encode(
    protocol: GraphicsProtocol,
    mut image: RgbaImage,
    mode: CoverMode,
    background: [u8; 3],
) -> io::Result<Vec<u8>> {
    let (width, height) = image.dimensions();
    if protocol == GraphicsProtocol::Sixel {
        use icy_sixel::{EncodeOptions, PixelAspectRatio, SixelImage};
        composite_background(&mut image, background);
        let options = EncodeOptions {
            max_colors: if mode == CoverMode::StaticGlow {
                64
            } else {
                32
            },
            diffusion: 0.0,
            ..Default::default()
        };
        let text = SixelImage::try_from_rgba(image.into_raw(), width as usize, height as usize)
            .and_then(|image| {
                image
                    .with_aspect_ratio(PixelAspectRatio::Square)
                    .encode_with(&options)
            })
            .map_err(io::Error::other)?;
        // Raster attributes already declare square pixels.
        let (_, payload) = text
            .split_once('q')
            .ok_or_else(|| io::Error::other("Sixel header"))?;
        let mut encoded = b"\x1bPq".to_vec();
        encoded.extend_from_slice(payload.as_bytes());
        return Ok(encoded);
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(
        &mut png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Sub,
    )
    .write_image(&image, width, height, image::ExtendedColorType::Rgba8)
    .map_err(io::Error::other)?;
    Ok(STANDARD.encode(png).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::config::AppConfig;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    fn context() -> FrameContext {
        FrameContext {
            area: Rect::new(0, 0, 80, 24),
            tab: SourceTab::Local,
            view: PlayerView::Split,
            ytm: false,
            palette: GlyphPalette::Pixel,
        }
    }

    fn manager(protocol: GraphicsProtocol) -> GraphicsManager {
        let mut manager = GraphicsManager::default();
        manager.set_caps(TerminalCaps {
            protocol,
            cell: Some((8, 16)),
            background: [12; 3],
            reason: "",
        });
        manager.begin_frame(context(), false);
        manager
    }

    fn request(rect: Rect) -> PlacementRequest {
        PlacementRequest {
            surface: Surface::Cover,
            rect,
            texture_key: 10,
            source: RasterSource::Cover(Arc::new(CoverTexture::procedural(10))),
            mode: CoverMode::StaticGlow,
            angle: 0.0,
        }
    }

    fn control_worker(manager: &mut GraphicsManager) -> (Receiver<Job>, Sender<Encoded>) {
        let (covers, jobs) = unbounded();
        let (done, results) = unbounded();
        manager.encoder = Some(Encoder {
            covers,
            cards: unbounded().0,
            results,
            epoch: Arc::new(AtomicU64::new(0)),
        });
        (jobs, done)
    }

    #[test]
    fn an_animation_reuses_encoded_phases_and_holds_its_frame_on_a_slow_miss() {
        for protocol in [
            GraphicsProtocol::Kitty,
            GraphicsProtocol::Sixel,
            GraphicsProtocol::ITerm2,
        ] {
            for mode in [CoverMode::Disc, CoverMode::Spin3D] {
                let mut manager = manager(protocol);
                let (jobs, done) = control_worker(&mut manager);
                let rect = Rect::new(0, 0, 18, 8);
                let frame = |angle| PlacementRequest {
                    angle,
                    mode,
                    ..request(rect)
                };
                let step = TAU / f32::from(protocol.cycle_frames());
                assert_eq!(
                    (0..protocol.cycle_frames())
                        .map(|index| protocol.phase(f32::from(index) * step))
                        .collect::<Vec<_>>(),
                    (0..protocol.cycle_frames()).collect::<Vec<_>>()
                );
                assert!(!manager.request(frame(0.0)));
                let first = jobs.try_recv().unwrap();
                let first_serial = first.serial;
                done.send(first.encode()).unwrap();
                manager.begin_frame(context(), false);
                assert!(manager.request(frame(0.0)));
                let first_ready =
                    Arc::clone(manager.surfaces[&Surface::Cover].ready.as_ref().unwrap());
                manager.present(Vec::new()).unwrap();
                manager
                    .surfaces
                    .get_mut(&Surface::Cover)
                    .unwrap()
                    .last_submit = Some(Instant::now() - Duration::from_secs(3));
                assert!(manager.request(frame(step)));
                let second = jobs.try_recv().unwrap();
                let second_serial = second.serial;
                for _ in 0..4 {
                    manager.begin_frame(context(), false);
                    assert!(manager.request(frame(step)));
                    assert_eq!(manager.wanted[&Surface::Cover].serial, first_serial);
                    assert!(jobs.is_empty());
                }
                done.send(second.encode()).unwrap();
                manager.begin_frame(context(), false);
                assert!(manager.request(frame(step)));
                assert_eq!(manager.wanted[&Surface::Cover].serial, second_serial);
                let mut output = Vec::new();
                assert!(!manager.prepare_output(&mut output).unwrap());
                assert!(
                    output.is_empty(),
                    "updating a frame must not erase the old one first"
                );
                manager.present(&mut output).unwrap();
                manager.begin_frame(context(), false);
                assert!(manager.request(frame(-TAU)));
                let state = &manager.surfaces[&Surface::Cover];
                assert!(Arc::ptr_eq(state.ready.as_ref().unwrap(), &first_ready));
                assert!(jobs.is_empty() && state.pending.is_none());

                assert!(manager.request(PlacementRequest {
                    texture_key: 11,
                    ..frame(0.0)
                }));
                assert_eq!(jobs.try_recv().unwrap().key.texture, 11);
                assert!(manager.surfaces[&Surface::Cover].frames.is_empty());
            }
        }
    }

    #[test]
    fn sixel_present_stays_above_the_next_text_row_for_all_cover_modes() {
        let rect = Rect::new(4, 5, 12, 5);
        for mode in [CoverMode::Disc, CoverMode::Spin3D, CoverMode::StaticGlow] {
            let mut manager = manager(GraphicsProtocol::Sixel);
            manager.set_caps(TerminalCaps::sixel_for_test());
            manager.begin_frame(context(), false);
            let (jobs, results) = control_worker(&mut manager);
            let placement = || PlacementRequest {
                mode,
                ..request(rect)
            };
            assert!(!manager.request(placement()));
            let job = jobs.recv().unwrap();
            assert_eq!(job.key.size, (96, 84));
            let encoded = job.encode();
            let raster =
                icy_sixel::SixelImage::decode(&encoded.ready.as_ref().unwrap().data).unwrap();
            assert_eq!(raster.dimensions(), (96, 84));
            assert!(raster.dimensions().1.div_ceil(6) * 6 <= usize::from(rect.height) * 17);
            results.send(encoded).unwrap();
            manager.begin_frame(context(), false);
            assert!(manager.request(placement()));
            assert!(!manager.prepare_output(Vec::new()).unwrap());
            let mut output = Vec::new();
            manager.present(&mut output).unwrap();
            assert!(output.starts_with(b"\x1b7\x1b[6;5H\x1bPq"));
            assert!(output.ends_with(b"\x1b\\\x1b8"));
        }
    }

    #[test]
    fn sixel_animations_keep_the_full_rectangle() {
        let mut manager = manager(GraphicsProtocol::Sixel);
        let (jobs, _) = control_worker(&mut manager);
        let rect = Rect::new(0, 0, 240, 60);
        assert!(!manager.request(PlacementRequest {
            mode: CoverMode::Disc,
            ..request(rect)
        }));
        assert_eq!(jobs.try_recv().unwrap().key.size, (1920, 960));
    }

    #[test]
    fn native_zen_hands_keep_their_placements_and_clear_on_hide() {
        for protocol in [
            GraphicsProtocol::Kitty,
            GraphicsProtocol::Sixel,
            GraphicsProtocol::ITerm2,
        ] {
            let config = AppConfig::default();
            let (mut app, _, _) = App::for_test(config);
            app.config.glyph_palette = GlyphPalette::Pixel;
            app.config.cover_mode = CoverMode::StaticGlow;
            app.config.visualizer_mode = crate::core::types::VisualizerMode::Perimeter;
            app.graphics.set_caps(manager(protocol).caps());
            app.view_mode = PlayerView::CoverOnly;
            app.toggle_zen_hands();
            let (jobs, done) = control_worker(&mut app.graphics);
            let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
            let mut draw = |app: &mut App| {
                terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
            };
            draw(&mut app);
            let mut cover_rect = None;
            for job in jobs.try_iter() {
                if matches!(job.surface, Surface::HandLeft | Surface::HandRight) {
                    done.send(job.encode()).unwrap();
                } else {
                    cover_rect = Some((job.key.size.0 / 8, job.key.size.1 / 16));
                }
            }
            draw(&mut app);
            let left = app.graphics.wanted[&Surface::HandLeft].rect;
            let right = app.graphics.wanted[&Surface::HandRight].rect;
            assert_eq!(left.x, 0);
            assert_eq!(right.right(), 120);
            assert!(left.right() >= 8 && right.width >= 8);
            assert!((left.y * 2 + left.height).abs_diff(right.y * 2 + right.height) <= 1);
            let (cover_width, _) = cover_rect.unwrap();
            let cover_left = (120 - cover_width as u16) / 2;
            // The six-cell perimeter grows twelve columns to either side.
            assert_eq!(left.right() + 14, cover_left);
            assert_eq!(right.left(), cover_left + cover_width as u16 + 14);
            let mut output = Vec::new();
            assert!(!app.graphics.prepare_output(&mut output).unwrap());
            app.graphics.present(&mut output).unwrap();
            draw(&mut app);
            output.clear();
            assert!(!app.graphics.prepare_output(&mut output).unwrap());
            app.graphics.present(&mut output).unwrap();
            assert!(output.is_empty());

            app.show_help = true;
            draw(&mut app);
            assert!(app.graphics.wanted.is_empty());
            assert_eq!(
                app.graphics.prepare_output(Vec::new()).unwrap(),
                protocol != GraphicsProtocol::Kitty
            );
            assert!(app.graphics.active.is_empty());
            app.show_help = false;
            draw(&mut app);
            assert!(app.graphics.wanted.contains_key(&Surface::HandRight));
            app.graphics.present(Vec::new()).unwrap();
            app.toggle_zen_hands();
            draw(&mut app);
            assert!(!app.graphics.wanted.contains_key(&Surface::HandLeft));
            assert!(!app.graphics.wanted.contains_key(&Surface::HandRight));
            assert_eq!(
                app.graphics.prepare_output(Vec::new()).unwrap(),
                protocol != GraphicsProtocol::Kitty
            );
            assert!(app.graphics.active.is_empty());
        }
    }

    fn seed(manager: &mut GraphicsManager, rect: Rect) {
        let width = u32::from(rect.width) * 8;
        let height = u32::from(rect.height) * 16;
        let height = if manager.caps.protocol == GraphicsProtocol::Sixel {
            sixel_height(height)
        } else {
            height
        };
        let image = RgbaImage::from_pixel(width, height, image::Rgba([100, 50, 20, 255]));
        manager.surfaces.insert(
            Surface::Cover,
            SurfaceState {
                ready: Some(Arc::new(Ready {
                    serial: 1,
                    key: RasterKey {
                        texture: 10,
                        size: (width, height),
                        phase: 0,
                        mode: CoverMode::StaticGlow,
                    },
                    data: encode(
                        manager.caps.protocol,
                        image,
                        CoverMode::StaticGlow,
                        manager.caps.background(),
                    )
                    .unwrap(),
                })),
                ..Default::default()
            },
        );
    }

    #[test]
    fn protocol_sequences_are_framed_and_kitty_chunks_are_bounded() {
        let rect = Rect::new(3, 5, 6, 4);
        let mut bytes = vec![];
        kitty(&mut bytes, 42, rect, &vec![b'a'; 9000]).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        let chunks: Vec<_> = text.split_terminator("\x1b\\").collect();
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].starts_with("\x1b_Ga=T,f=100,i=42,p=42,c=6,r=4,q=2,C=1,m=1;"));
        assert!(chunks[1].starts_with("\x1b_Gm=1;"));
        assert!(chunks[2].starts_with("\x1b_Gm=0;"));
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.split_once(';').unwrap().1.len())
                .collect::<Vec<_>>(),
            [4096, 4096, 808]
        );
        bytes.clear();
        kitty_delete(&mut bytes, 42).unwrap();
        assert!(bytes.starts_with(b"\x1b_Ga=d,d=i,i=42,q=2\x1b\\"));
        assert_eq!(KITTY_DELETE_ALL, b"\x1b_Ga=d,d=A,q=2\x1b\\");
        bytes.clear();
        iterm(&mut bytes, rect, b"AAAA").unwrap();
        assert_eq!(
            bytes,
            b"\x1b]1337;File=inline=1;width=6;height=4;preserveAspectRatio=0:AAAA\x07"
        );
        let sixel = encode(
            GraphicsProtocol::Sixel,
            RgbaImage::from_pixel(9, 15, image::Rgba([20, 40, 60, 255])),
            CoverMode::StaticGlow,
            [12; 3],
        )
        .unwrap();
        assert!(sixel.starts_with(b"\x1bPq"));
        assert!(sixel.ends_with(b"\x1b\\"));
        // Sixel encodes in 6-pixel vertical bands, so height 15 pads to 18.
        assert_eq!(
            icy_sixel::SixelImage::decode(&sixel).unwrap().dimensions(),
            (9, 18)
        );
    }

    #[test]
    fn sixel_composites_transparent_and_antialiased_pixels_over_terminal_background() {
        let background = [12; 3];
        let rgba = [[255, 0, 0, 0], [112, 62, 12, 128], [20, 40, 60, 255]];
        let image = RgbaImage::from_fn(3, 6, |x, _| image::Rgba(rgba[x as usize]));
        let mut composited = image.clone();
        composite_background(&mut composited, background);
        assert_eq!(composited.get_pixel(0, 0).0, [12, 12, 12, 255]);
        assert_eq!(composited.get_pixel(1, 0).0, [62, 37, 12, 255]);
        assert_eq!(composited.get_pixel(2, 0).0, rgba[2]);
        let encode_sixel =
            |image| encode(GraphicsProtocol::Sixel, image, CoverMode::Disc, background).unwrap();
        assert_eq!(encode_sixel(image), encode_sixel(composited));
    }

    #[test]
    fn kitty_and_iterm_png_keep_cover_and_hand_alpha() {
        let texture = CoverTexture::procedural(7);
        let images = [
            texture.raster(96, 72, CoverMode::Disc, 0.0),
            texture.raster(96, 72, CoverMode::Spin3D, 0.8),
            image::load_from_memory(include_bytes!("../../assets/hand_left.png"))
                .unwrap()
                .into_rgba8(),
            image::load_from_memory(include_bytes!("../../assets/hand_right.png"))
                .unwrap()
                .into_rgba8(),
        ];
        for image in images {
            assert!(image.pixels().any(|pixel| pixel[3] == 0));
            for protocol in [GraphicsProtocol::Kitty, GraphicsProtocol::ITerm2] {
                let data = encode(protocol, image.clone(), CoverMode::Disc, [12; 3]).unwrap();
                let png = STANDARD.decode(data).unwrap();
                let decoded = image::load_from_memory(&png).unwrap().into_rgba8();
                assert_eq!(decoded, image);
            }
        }
    }

    #[test]
    fn unchanged_static_rect_sends_nothing_even_when_angle_changes() {
        for protocol in [
            GraphicsProtocol::Kitty,
            GraphicsProtocol::Sixel,
            GraphicsProtocol::ITerm2,
        ] {
            let rect = Rect::new(3, 5, 8, 4);
            let mut manager = manager(protocol);
            seed(&mut manager, rect);
            assert!(manager.request(request(rect)));
            let mut output = vec![];
            assert!(!manager.prepare_output(&mut output).unwrap());
            manager.present(&mut output).unwrap();
            assert!(output.starts_with(b"\x1b7\x1b[6;4H"));
            assert!(output.ends_with(b"\x1b8"));

            output.clear();
            manager.begin_frame(context(), false);
            let mut input = request(rect);
            input.angle = 2.5;
            assert!(manager.request(input));
            assert!(!manager.prepare_output(&mut output).unwrap());
            manager.present(&mut output).unwrap();
            assert!(output.is_empty());
            assert!(manager.encoder.is_none());
        }
    }

    #[test]
    fn moving_and_hiding_placements_clear_old_pixels() {
        for protocol in [
            GraphicsProtocol::Kitty,
            GraphicsProtocol::Sixel,
            GraphicsProtocol::ITerm2,
        ] {
            let rect = Rect::new(3, 5, 8, 4);
            let mut manager = manager(protocol);
            let mut output = vec![];
            seed(&mut manager, rect);
            assert!(manager.request(request(rect)));
            manager.present(&mut output).unwrap();
            manager.begin_frame(context(), false);
            let shifted = Rect { y: 7, ..rect };
            assert!(manager.request(request(shifted)));
            output.clear();
            assert_eq!(
                manager.prepare_output(&mut output).unwrap(),
                protocol != GraphicsProtocol::Kitty
            );
            if protocol == GraphicsProtocol::Kitty {
                assert!(output.starts_with(b"\x1b_Ga=d,d=i,i=1"));
            }
            manager.present(&mut output).unwrap();
            assert_eq!(manager.active[&Surface::Cover].rect, shifted);

            manager.begin_frame(context(), true);
            assert!(!manager.request(request(shifted)));
            assert_eq!(
                manager.prepare_output(&mut output).unwrap(),
                protocol != GraphicsProtocol::Kitty
            );
            assert!(manager.active.is_empty());
            manager.begin_frame(context(), false);
            assert!(manager.request(request(shifted)));
        }
    }

    #[test]
    fn resize_palette_screen_and_exit_invalidate_the_placements() {
        let rect = Rect::new(3, 5, 8, 4);
        for action in 0..4 {
            let mut manager = manager(GraphicsProtocol::Kitty);
            let mut output = vec![];
            seed(&mut manager, rect);
            assert!(manager.request(request(rect)));
            manager.present(&mut output).unwrap();
            output.clear();
            match action {
                0 => manager.resize(),
                1 => manager.begin_frame(
                    FrameContext {
                        palette: GlyphPalette::Ascii,
                        ..context()
                    },
                    false,
                ),
                2 => manager.begin_frame(
                    FrameContext {
                        view: PlayerView::CoverOnly,
                        ..context()
                    },
                    false,
                ),
                _ => manager.cleanup(&mut output).unwrap(),
            }
            manager.prepare_output(&mut output).unwrap();
            assert_eq!(output, KITTY_DELETE_ALL);
            assert!(manager.surfaces.is_empty() && manager.active.is_empty());
        }
    }

    #[test]
    fn g_cycles_without_persisting_the_terminal_fallback() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let press = |app: &mut App| {
            crate::ui::input::handle_event(
                app,
                Event::Key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            );
        };
        for (palette, name, label) in [
            (GlyphPalette::Ascii, "ASCII", "g:ascii"),
            (GlyphPalette::HalfBlock, "Pixel", "g:pixel"),
            (GlyphPalette::Pixel, "HD", "g:hd"),
        ] {
            app.config.glyph_palette = palette;
            assert_eq!(palette.display_name(), name);
            assert_eq!(
                crate::ui::cover_pane::mode_buttons(&app, String::new())[2].0,
                label
            );
        }
        assert!(
            app.graphics
                .caps()
                .description()
                .starts_with("Графика · Pixel · ")
        );
        app.config = AppConfig::default();
        assert_eq!(app.config.glyph_palette, GlyphPalette::Ascii);
        press(&mut app);
        assert_eq!(app.config.glyph_palette, GlyphPalette::HalfBlock);
        press(&mut app);
        assert_eq!(
            app.graphics.caps().effective(app.config.glyph_palette),
            GlyphPalette::HalfBlock
        );
        let saved = serde_json::to_value(&app.config).unwrap();
        assert_eq!(saved["glyph_palette"], "Pixel");
        let restored: AppConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.glyph_palette, GlyphPalette::Pixel);
        press(&mut app);
        assert_eq!(app.config.glyph_palette, GlyphPalette::Ascii);
    }

    #[test]
    fn static_cover_encodes_within_the_worker_budget() {
        let texture = CoverTexture::procedural(7);
        let image = texture.raster(192, 192, CoverMode::StaticGlow, 0.0);
        for protocol in [
            GraphicsProtocol::Kitty,
            GraphicsProtocol::Sixel,
            GraphicsProtocol::ITerm2,
        ] {
            let image = image.clone();
            let start = Instant::now();
            let data = encode(protocol, image, CoverMode::StaticGlow, [12; 3]).unwrap();
            let elapsed = start.elapsed();
            eprintln!("{protocol:?}: {elapsed:?}, {} bytes", data.len());
            let budget = if cfg!(debug_assertions) {
                Duration::from_millis(750)
            } else {
                Duration::from_millis(167)
            };
            assert!(elapsed < budget, "{protocol:?}: {elapsed:?}");
        }
    }
}
