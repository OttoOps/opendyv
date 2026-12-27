use super::*;
use crate::privacy::{
    AppMatch, AppPolicyMode, AppRule, MASK_FILL, MaskSource, MaskStyle, NormalizedRect, PolicyEdit, PolicyOrigin,
    PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, Reveal, RevealFor, RevealTarget,
    RuleMode, RuleScope, SourceFault, Unavailable, paint_region_preview, staleness_limit,
};
use crate::window_tracking::{
    WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
};

const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const FPS: u32 = 4;
const SCALES: [((usize, usize), (usize, usize)); 4] =
    [((1920, 1080), (1280, 720)), ((2560, 1440), (960, 540)), ((1280, 720), (640, 360)), ((640, 360), (640, 360))];

type Block = (usize, usize, usize, usize);

fn blocks((width, height): (usize, usize)) -> [Block; 4] {
    [
        (101, 77, 333, 201),
        (width / 2, height / 2, width / 2 + 160, height / 2 + 96),
        (1, 1, 8, 6),
        (width - 13, height - 9, width, height),
    ]
}

fn background(x: usize, y: usize) -> [u8; 4] {
    let level = 96 + ((x * 7 + y * 3) % 64) as u8;
    [level, level, level, 255]
}

fn paint_frame((width, height): (usize, usize), magenta: impl Fn(usize, usize) -> bool) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&if magenta(x, y) { MAGENTA } else { background(x, y) });
        }
    }
    rgba
}

fn with_blocks(size: (usize, usize), blocks: &[Block]) -> Vec<u8> {
    paint_frame(size, |x, y| blocks.iter().any(|&(x0, y0, x1, y1)| (x0..x1).contains(&x) && (y0..y1).contains(&y)))
}

fn display((width, height): (usize, usize)) -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Test-1".into(),
        x: 0,
        y: 0,
        width: width as u32,
        height: height as u32,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn capturer(source: (usize, usize), max_width: usize, frames: Vec<Vec<u8>>) -> H264ScreenCapturer {
    receiving_capturer(source, max_width, FPS, frames, &ReceivedAt::default(), &Arc::default())
}

fn receiving_capturer(
    source: (usize, usize),
    max_width: usize,
    fps: u32,
    frames: Vec<Vec<u8>>,
    received: &ReceivedAt,
    newest: &Arc<AtomicBool>,
) -> H264ScreenCapturer {
    let frames = frames
        .into_iter()
        .map(|rgba| Ok(CapturedFrame { width: source.0, height: source.1, rgba, updated_display: None, generation: 0 }))
        .collect();
    let backend = MockBackend::new(frames, Arc::new(AtomicBool::new(false))).receiving(received, newest);
    H264ScreenCapturer::from_opened(
        OpenedBackend {
            backend: Box::new(backend),
            display: display(source),
            coordinate_space: DisplayCoordinateSpace::Physical,
            initial_source_size: (source.0 as u32, source.1 as u32),
        },
        max_width as u32,
        fps,
    )
    .unwrap()
}

fn masked(
    source: (usize, usize),
    max_width: usize,
    frames: Vec<Vec<u8>>,
    provider: &Arc<PrivacyMaskProvider>,
) -> H264ScreenCapturer {
    let mut capturer = capturer(source, max_width, frames);
    capturer.set_privacy(Arc::clone(provider));
    capturer
}

fn region(id: &str, kind: RegionKind, (x0, y0, x1, y1): Block, (width, height): (usize, usize)) -> RegionMask {
    let (w, h) = (width as f64, height as f64);
    RegionMask {
        id: id.into(),
        label: format!("Region {id}"),
        kind,
        display: None,
        rect: NormalizedRect::new(x0 as f64 / w, y0 as f64 / h, (x1 - x0) as f64 / w, (y1 - y0) as f64 / h).unwrap(),
        enabled: true,
        scope: RuleScope::Persistent,
    }
}

fn exclusions(source: (usize, usize), blocks: &[Block]) -> Vec<RegionMask> {
    blocks
        .iter()
        .enumerate()
        .map(|(index, &block)| region(&format!("z{index}"), RegionKind::Exclude, block, source))
        .collect()
}

fn provider(policy: PrivacyPolicy) -> Arc<PrivacyMaskProvider> {
    Arc::new(PrivacyMaskProvider::new(PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap()))
}

fn decode(decoder: &mut Decoder, frame: &EncodedVideoFrame) -> Vec<u8> {
    let yuv = decoder.decode(&frame.annex_b).unwrap().expect("decodable frame");
    assert_eq!(yuv.dimensions(), (frame.width as usize, frame.height as usize));
    let mut rgb = vec![0; frame.width as usize * frame.height as usize * 3];
    yuv.write_rgb8(&mut rgb);
    rgb
}

fn magenta_pixels(rgb: &[u8]) -> usize {
    rgb.as_chunks::<3>().0.iter().filter(|[r, g, b]| r.saturating_sub(*g) > 48 && b.saturating_sub(*g) > 48).count()
}

fn dark_share(rgb: &[u8], width: usize, (x0, y0, x1, y1): Block) -> f64 {
    let dark = (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| (y * width + x) * 3))
        .filter(|&index| rgb[index..index + 3].iter().all(|&channel| channel < 48))
        .count();
    dark as f64 / ((x1 - x0) * (y1 - y0)) as f64
}

fn is_idr(frame: &EncodedVideoFrame) -> bool {
    frame.is_keyframe && inspect_annex_b_frame(&frame.annex_b).has_idr
}

/// A window tracker on a clock of its own: each frame's pixels arrive a second after the last
/// frame's, and the tracker reads the windows just before and just after they arrive.
struct Windows {
    publisher: WindowSnapshotPublisher,
    received: ReceivedAt,
    newest: Arc<AtomicBool>,
    clock: Instant,
    frames: std::cell::Cell<u32>,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            publisher: WindowSnapshotPublisher::default(),
            received: ReceivedAt::default(),
            newest: Arc::new(AtomicBool::new(true)),
            clock: Instant::now(),
            frames: std::cell::Cell::new(0),
        }
    }
}

impl Windows {
    const READ_GAP: Duration = Duration::from_millis(10);

    /// The instant the next frame's pixels arrive.
    fn arrive(&self) -> Instant {
        self.frames.set(self.frames.get() + 1);
        let at = self.clock + Duration::from_secs(u64::from(self.frames.get()));
        *self.received.lock().unwrap() = Some(at);
        at
    }

    /// The next frame shows `blocks` as windows that stay put. Returns the later reading's serial.
    fn show(&self, blocks: &[Block]) -> u64 {
        let at = self.arrive();
        self.publish(at - Self::READ_GAP, blocks);
        self.publish(at + Self::READ_GAP, blocks)
    }

    fn publish(&self, taken_at: Instant, blocks: &[Block]) -> u64 {
        let windows = (1..)
            .zip(blocks)
            .map(|(id, &(x0, y0, x1, y1))| WindowInfo {
                id: WindowId(id),
                app_id: Some("org.example.Vault".into()),
                bounds: WindowRect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32),
                z_index: id as u32,
                is_visible: true,
                ..WindowInfo::default()
            })
            .collect();
        self.publish_windows(taken_at, windows)
    }

    /// The next frame shows `windows`, which stay put.
    fn show_windows(&self, windows: &[WindowInfo]) {
        let at = self.arrive();
        self.publish_windows(at - Self::READ_GAP, windows.to_vec());
        self.publish_windows(at + Self::READ_GAP, windows.to_vec());
    }

    fn publish_windows(&self, taken_at: Instant, windows: Vec<WindowInfo>) -> u64 {
        let capability = WindowTrackingCapability::Full;
        let query = WindowQuery {
            taken_at,
            capability,
            windows,
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        };
        self.publish_query(query)
    }

    fn publish_query(&self, query: WindowQuery) -> u64 {
        self.publisher.publish_query(query).serial()
    }

    /// Every tracker reading around the next frame fails.
    fn fail(&self) {
        let at = self.arrive();
        for taken_at in [at - Self::READ_GAP, at + Self::READ_GAP] {
            self.publisher.publish_failure(taken_at, "query failed");
        }
    }

    fn provider(&self, policy: PrivacyPolicy) -> Arc<PrivacyMaskProvider> {
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(self.publisher.clone()))
    }

    fn masked(
        &self,
        source: (usize, usize),
        max_width: usize,
        frames: Vec<Vec<u8>>,
        provider: &Arc<PrivacyMaskProvider>,
    ) -> H264ScreenCapturer {
        let mut capturer = receiving_capturer(source, max_width, FPS, frames, &self.received, &self.newest);
        capturer.set_privacy(Arc::clone(provider));
        capturer
    }
}

fn deny_vault() -> PrivacyPolicy {
    PrivacyPolicy {
        app_rules: vec![AppRule {
            enabled: true,
            id: "vault".into(),
            label: "Vault".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
            scope: RuleScope::Persistent,
        }],
        ..PrivacyPolicy::default()
    }
}

#[test]
fn magenta_under_exclusions_never_decodes_at_native_odd_and_downscaled_sizes() {
    for (source, encoded) in SCALES {
        let blocks = blocks(source);
        let provider = provider(PrivacyPolicy {
            regions: exclusions(source, &blocks),
            mask_style: MaskStyle::SolidBlack,
            ..PrivacyPolicy::default()
        });
        let frames = vec![with_blocks(source, &blocks); 3];
        assert!(frames[0].as_chunks::<4>().0.contains(&MAGENTA));
        let mut capturer = masked(source, encoded.0, frames, &provider);
        let mut decoder = Decoder::new().unwrap();
        for index in 0..3 {
            let frame = capturer.capture_and_encode().unwrap();
            assert_eq!((frame.width as usize, frame.height as usize), encoded, "{source:?}");
            let rgb = decode(&mut decoder, &frame);
            assert_eq!(magenta_pixels(&rgb), 0, "{source:?} -> {encoded:?} frame {index}");
            let scale = |value: usize, from: usize, to: usize| value * to / from;
            let (x0, y0, x1, y1) = blocks[1];
            let center = (
                scale(x0, source.0, encoded.0) + 4,
                scale(y0, source.1, encoded.1) + 4,
                scale(x1, source.0, encoded.0) - 4,
                scale(y1, source.1, encoded.1) - 4,
            );
            assert!(dark_share(&rgb, encoded.0, center) > 0.95, "{source:?}: mask fill missing");
        }
        assert_eq!(provider.health().fail_closed(), None);
    }
}

#[test]
fn accessibility_matches_that_disappear_during_capture_stay_masked() {
    for (shield, label) in
        [(crate::Shield::MaskPasswordFields, "Password"), (crate::Shield::RedactSecretPatterns, "Secret")]
    {
        use crate::privacy::a11y::Reading;
        let source = (640, 360);
        let mut policy = PrivacyPolicy::default();
        policy.shields.set(shield, true);
        let windows = Windows::default();
        windows.publish(Instant::now(), &[]);
        let provider = windows.provider(policy);
        provider.set_password_readings([
            Ok(Reading { rects: vec![(WindowRect::new(93, 69, 248, 140), label)], focused: None }),
            Ok(Reading::default()),
        ]);
        let mut capturer = masked(source, 320, vec![with_blocks(source, &[blocks(source)[0]]); 2], &provider);
        let mut decoder = Decoder::new().unwrap();
        let first = capturer.capture_and_encode().unwrap();
        assert_eq!(first.fail_closed, None);
        assert_eq!(magenta_pixels(&decode(&mut decoder, &first)), 0);
        assert!(magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap())) > 100);
    }
}

#[test]
fn accessibility_source_refuses_startup_masks_before_encoding_and_recovers() {
    use crate::privacy::{MissingSource, ProbeError, Shield, a11y::Reading};
    for (shield, detector, label) in [
        (Shield::MaskPasswordFields, MaskSource::PasswordFields, "Password"),
        (Shield::RedactSecretPatterns, MaskSource::SecretPatterns, "Secret"),
    ] {
        let source = (640, 360);
        let mut policy = PrivacyPolicy::default();
        policy.shields.set(shield, true);
        let windows = Windows::default();
        let provider = windows.provider(policy);
        provider.set_password_reading(Err(ProbeError));
        assert_eq!(
            provider.check_sources(&display(source), FPS),
            Err(MissingSource::Shield { shield, needs: detector })
        );
        windows.publish(Instant::now(), &[]);
        provider.set_password_reading(Ok(Reading::default()));
        provider.check_sources(&display(source), FPS).unwrap();
        let mut capturer = windows.masked(source, 320, vec![with_blocks(source, &[blocks(source)[0]]); 6], &provider);
        let mut decoder = Decoder::new().unwrap();
        *windows.received.lock().unwrap() = Some(Instant::now() - Duration::from_secs(3));
        windows.newest.store(false, Ordering::Release);
        let stale = capturer.capture_and_encode().unwrap();
        assert_eq!(stale.fail_closed, Some(Unavailable { source: detector, fault: SourceFault::Stale }));
        assert_eq!(magenta_pixels(&decode(&mut decoder, &stale)), 0);
        *windows.received.lock().unwrap() = None;
        let first = capturer.capture_and_encode().unwrap();
        assert!(magenta_pixels(&decode(&mut decoder, &first)) > 100);
        provider.health().record_keyframe_written(first.protect_epoch);
        provider.set_password_reading(Ok(Reading {
            rects: vec![(WindowRect::new(93, 69, 248, 140), label)],
            focused: None,
        }));
        *windows.received.lock().unwrap() = Some(Instant::now());
        let hidden = capturer.capture_and_encode().unwrap();
        assert!(is_idr(&hidden) && hidden.protect_epoch > first.protect_epoch);
        assert_eq!(magenta_pixels(&decode(&mut decoder, &hidden)), 0);
        assert!(provider.health().frame_mask().unwrap().masks_point(120., 100.));
        provider.health().record_keyframe_written(hidden.protect_epoch);
        provider.set_password_reading(Err(ProbeError));
        let failed = capturer.capture_and_encode().unwrap();
        assert!(is_idr(&failed));
        assert_eq!(failed.fail_closed, Some(Unavailable { source: detector, fault: SourceFault::Failed }));
        assert_eq!(provider.health().fail_closed(), failed.fail_closed);
        assert_eq!(magenta_pixels(&decode(&mut decoder, &failed)), 0);
        provider.set_password_reading(Ok(Reading::default()));
        provider.policy().update(PolicyEdit::SetMaskStyle(MaskStyle::SolidBlack), PolicyOrigin::Session).unwrap();
        let retained = capturer.capture_and_encode().unwrap();
        assert_eq!(retained.fail_closed, None);
        assert_eq!(magenta_pixels(&decode(&mut decoder, &retained)), 0);
        *windows.received.lock().unwrap() = None;
        assert!(magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap())) > 100);
        assert_eq!(provider.health().fail_closed(), None);
    }
}

#[test]
fn mask_added_between_frames_flushes_the_reference_with_an_idr() {
    let (source, encoded) = ((1920, 1080), (1280, 720));
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy::default());
    let health = provider.health();
    let mut capturer = masked(source, encoded.0, vec![with_blocks(source, &blocks); 4], &provider);
    let mut decoder = Decoder::new().unwrap();

    let first = capturer.capture_and_encode().unwrap();
    assert!(magenta_pixels(&decode(&mut decoder, &first)) > 1000, "frame 0 streams the unmasked decoy");
    assert_eq!(first.protect_epoch, 0);
    health.record_keyframe_written(first.protect_epoch);

    for zone in exclusions(source, &blocks) {
        provider.policy().update(PolicyEdit::AddRegion(zone), PolicyOrigin::Profile).unwrap();
    }
    let epoch = health.protect_epoch();
    assert!(epoch > 0);

    let flush = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&flush), "the first masked frame must be an IDR");
    assert_eq!(flush.protect_epoch, epoch);
    assert_eq!(magenta_pixels(&decode(&mut decoder, &flush)), 0);
    assert_eq!(magenta_pixels(&decode(&mut Decoder::new().unwrap(), &flush)), 0);
    health.record_keyframe_written(flush.protect_epoch);

    for index in 2..4 {
        let frame = capturer.capture_and_encode().unwrap();
        assert!(!frame.is_keyframe, "frame {index} after the written flush is a P-frame");
        assert_eq!(frame.protect_epoch, epoch);
        assert_eq!(magenta_pixels(&decode(&mut decoder, &frame)), 0, "frame {index}");
    }
}

/// A reveal that started long enough ago to lapse in `left`.
fn lapsing(target: RevealTarget, left: Duration) -> PolicyEdit {
    PolicyEdit::Reveal(Reveal::new(target, RevealFor::Seconds15, Instant::now() + left - Duration::from_secs(15)))
}

#[test]
fn a_timed_reveal_shows_its_region_and_masks_it_again_behind_an_idr_when_it_lapses() {
    let source = (640, 360);
    let blocks = [blocks(source)[0]];
    let provider = provider(PrivacyPolicy { regions: exclusions(source, &blocks), ..PrivacyPolicy::default() });
    let health = provider.health();
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks); 5], &provider);
    let mut decoder = Decoder::new().unwrap();
    let mut next = || {
        let frame = capturer.capture_and_encode().unwrap();
        health.record_keyframe_written(frame.protect_epoch);
        let shown = magenta_pixels(&decode(&mut decoder, &frame));
        (frame, shown)
    };
    assert_eq!(next().1, 0);
    assert_eq!(next().1, 0);

    let left = Duration::from_secs(2);
    let started = Instant::now();
    provider.policy().update(lapsing(RevealTarget::Region("z0".into()), left), PolicyOrigin::Session).unwrap();
    let state = provider.policy().load();
    let (frame, shown) = next();
    assert!(shown > 1000, "the region shows while it is revealed");
    let epoch = health.protect_epoch();
    assert_eq!(frame.protect_epoch, epoch);

    std::thread::sleep((started + left).saturating_duration_since(Instant::now()) + Duration::from_millis(20));
    assert_eq!(provider.policy().load(), state, "nothing edits the policy when the reveal lapses");
    let (frame, shown) = next();
    assert_eq!(shown, 0);
    assert!(is_idr(&frame) && frame.protect_epoch > epoch);
    assert_eq!(magenta_pixels(&decode(&mut Decoder::new().unwrap(), &frame)), 0);
    let (frame, shown) = next();
    assert!(!frame.is_keyframe && shown == 0);
}

#[test]
fn a_reveal_lifts_no_other_mask_over_its_area_and_not_the_curtain() {
    let source = (640, 360);
    let blocks = [blocks(source)[0]];
    let mut regions = exclusions(source, &blocks);
    regions.push(RegionMask { id: "over".into(), ..regions[0].clone() });
    let provider = provider(PrivacyPolicy { regions, ..PrivacyPolicy::default() });
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks); 4], &provider);
    let mut decoder = Decoder::new().unwrap();
    let mut shown = || magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap()));
    let edit = |edit| provider.policy().update(edit, PolicyOrigin::Session).unwrap();
    let minute = |id: &str| {
        PolicyEdit::Reveal(Reveal::new(RevealTarget::Region(id.into()), RevealFor::Seconds60, Instant::now()))
    };

    edit(minute("z0"));
    assert_eq!(shown(), 0, "the other region over the same area still masks it");
    edit(minute("over"));
    assert!(shown() > 1000, "both masks are revealed");
    edit(PolicyEdit::SetCurtain(true));
    assert_eq!(shown(), 0, "the curtain covers a revealed area");
    edit(PolicyEdit::SetCurtain(false));
    assert_eq!(shown(), 0, "the curtain ended both reveals");
}

#[test]
fn a_focus_reveal_masks_its_window_again_behind_an_idr_in_the_first_frame_after_focus_leaves() {
    let source = (640, 360);
    let blocks = [blocks(source)[0]];
    let (x0, y0, x1, y1) = blocks[0];
    let vault = |is_focused| WindowInfo {
        id: WindowId(1),
        app_id: Some("org.example.Vault".into()),
        bounds: WindowRect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32),
        z_index: 1,
        is_visible: true,
        is_focused,
        ..WindowInfo::default()
    };
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let mut capturer = windows.masked(source, 640, vec![with_blocks(source, &blocks); 4], &provider);
    let mut decoder = Decoder::new().unwrap();
    let mut next = || {
        let frame = capturer.capture_and_encode().unwrap();
        provider.health().record_keyframe_written(frame.protect_epoch);
        let shown = magenta_pixels(&decode(&mut decoder, &frame));
        (frame, shown)
    };
    windows.show_windows(&[vault(false)]);
    assert_eq!(next().1, 0);

    provider.reveal(RevealTarget::AppRule("vault".into()), RevealFor::WindowFocus).unwrap();
    windows.show_windows(&[vault(true)]);
    provider.follow_focus(&windows.publisher.load(), &display(source), staleness_limit(FPS));
    let (frame, shown) = next();
    assert!(shown > 1000, "the window shows while it has focus");

    windows.show_windows(&[vault(false)]);
    let (masked, shown) = next();
    assert_eq!(shown, 0);
    assert!(is_idr(&masked) && masked.protect_epoch > frame.protect_epoch);
    assert_eq!(provider.health().fail_closed(), None, "only the window is masked");
}

#[test]
fn a_focus_reveal_waits_for_a_reading_after_the_capture_before_it_shows_a_frame() {
    let source = (640, 360);
    let blocks = [blocks(source)[0]];
    let (x0, y0, x1, y1) = blocks[0];
    let bounds = WindowRect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32);
    let window = move |id, is_focused| WindowInfo {
        id: WindowId(id),
        app_id: Some(format!("org.example.App{id}")),
        bounds,
        z_index: id as u32,
        is_visible: true,
        is_focused,
        ..WindowInfo::default()
    };
    let windows = Windows::default();
    let provider = windows.provider(PrivacyPolicy { regions: exclusions(source, &blocks), ..PrivacyPolicy::default() });
    let received = Instant::now();
    let held = [window(1, true), window(2, false)];
    windows.publish_windows(received - Windows::READ_GAP, held.to_vec());
    provider.reveal(RevealTarget::Region("z0".into()), RevealFor::WindowFocus).unwrap();
    provider.follow_focus(&windows.publisher.load(), &display(source), staleness_limit(1));
    let mut capturer =
        receiving_capturer(source, 640, 1, vec![with_blocks(source, &blocks)], &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    *windows.received.lock().unwrap() = Some(received);

    let tracker = {
        let publisher = windows.publisher.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            let windows = Windows { publisher, ..Windows::default() };
            windows.publish_windows(received + Windows::READ_GAP, vec![window(1, false), window(2, true)])
        })
    };
    let frame = capturer.capture_and_encode().unwrap();
    tracker.join().unwrap();
    assert_eq!(
        magenta_pixels(&decode(&mut Decoder::new().unwrap(), &frame)),
        0,
        "the window that took focus during the capture stays masked"
    );
}

#[test]
fn idrs_repeat_until_a_keyframe_at_the_current_epoch_is_written() {
    let source = (640, 360);
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy::default());
    let health = provider.health();
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks); 6], &provider);

    let first = capturer.capture_and_encode().unwrap();
    health.record_keyframe_written(first.protect_epoch);
    assert!(!capturer.capture_and_encode().unwrap().is_keyframe);
    let zone = exclusions(source, &blocks).remove(0);
    provider.policy().update(PolicyEdit::AddRegion(zone), PolicyOrigin::Profile).unwrap();

    for index in 0..3 {
        assert!(is_idr(&capturer.capture_and_encode().unwrap()), "dropped flush {index} is replaced by another IDR");
    }
    health.record_keyframe_written(health.protect_epoch());
    assert!(!capturer.capture_and_encode().unwrap().is_keyframe);
}

#[test]
fn spotlight_shows_only_its_box() {
    let source = (1920, 1080);
    let spot = (600, 300, 1300, 800);
    let frames = vec![paint_frame(source, |x, y| !((spot.0..spot.2).contains(&x) && (spot.1..spot.3).contains(&y))); 2];
    for style in [MaskStyle::OpaqueLabeled, MaskStyle::SolidBlack] {
        let provider = provider(PrivacyPolicy {
            regions: vec![region("box", RegionKind::Spotlight, spot, source)],
            mask_style: style,
            ..PrivacyPolicy::default()
        });
        let mut capturer = masked(source, 1280, frames.clone(), &provider);
        let mut decoder = Decoder::new().unwrap();
        for _ in 0..2 {
            let frame = capturer.capture_and_encode().unwrap();
            let rgb = decode(&mut decoder, &frame);
            assert_eq!(magenta_pixels(&rgb), 0);
            assert!(dark_share(&rgb, 1280, (0, 0, 1280, 150)) > 0.95, "outside the spotlight is masked");
            let inside = (420..520).flat_map(|y| (420..840).map(move |x| (y * 1280 + x) * 3));
            let gray = inside.filter(|&i| (80..180).contains(&rgb[i]) && rgb[i].abs_diff(rgb[i + 2]) < 24).count();
            assert!(gray > 100 * 420 * 9 / 10, "the spotlight box stays visible");
        }
    }
}

#[test]
fn overlapping_exclusions_hide_their_union() {
    let source = (1280, 720);
    let cross = [(300, 100, 500, 600), (100, 300, 900, 420), (450, 350, 700, 650)];
    let provider = provider(PrivacyPolicy { regions: exclusions(source, &cross), ..PrivacyPolicy::default() });
    let mut capturer = masked(source, 640, vec![with_blocks(source, &cross); 3], &provider);
    let mut decoder = Decoder::new().unwrap();
    for _ in 0..3 {
        let rgb = decode(&mut decoder, &capturer.capture_and_encode().unwrap());
        assert_eq!(magenta_pixels(&rgb), 0);
    }
}

#[test]
fn curtain_blacks_out_the_stream_and_lifts_with_a_fresh_idr() {
    let source = (1280, 720);
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy::default());
    let health = provider.health();
    let mut capturer = masked(source, 1280, vec![with_blocks(source, &blocks); 4], &provider);
    let mut decoder = Decoder::new().unwrap();
    let first = capturer.capture_and_encode().unwrap();
    decode(&mut decoder, &first);
    health.record_keyframe_written(first.protect_epoch);

    provider.policy().update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    let curtain = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&curtain));
    let rgb = decode(&mut decoder, &curtain);
    assert_eq!(magenta_pixels(&rgb), 0);
    assert!(dark_share(&rgb, 1280, (0, 0, 1280, 720)) > 0.9);
    let caption = rgb.as_chunks::<3>().0.iter().filter(|pixel| pixel.iter().all(|&c| c > 160)).count();
    assert!(caption > 100, "the curtain carries its caption");
    let mask = health.frame_mask().unwrap();
    assert!(mask.mask.is_full() && mask.protect_epoch == curtain.protect_epoch);
    health.record_keyframe_written(curtain.protect_epoch);

    provider.policy().update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
    let lifted = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&lifted), "lowering the curtain resumes on a fresh IDR");
    assert_eq!(lifted.protect_epoch, curtain.protect_epoch);
    assert!(magenta_pixels(&decode(&mut Decoder::new().unwrap(), &lifted)) > 0);
    assert!(health.frame_mask().unwrap().mask.is_empty());
    assert!(!capturer.capture_and_encode().unwrap().is_keyframe);
}

#[test]
fn screen_guards_mask_the_stream_behind_an_idr_until_they_end() {
    let source = (1280, 720);
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy::default());
    let health = provider.health();
    let mut capturer = masked(source, 1280, vec![with_blocks(source, &blocks); 6], &provider);
    let mut decoder = Decoder::new().unwrap();
    let mut next = || {
        let frame = capturer.capture_and_encode().unwrap();
        health.record_keyframe_written(frame.protect_epoch);
        let rgb = decode(&mut decoder, &frame);
        (frame, rgb)
    };
    let (_, rgb) = next();
    assert!(magenta_pixels(&rgb) > 0);

    let display = display(source);
    let selecting = provider.policy().guard_display(&display, "Selecting a mask zone").unwrap();
    let (frame, rgb) = next();
    assert!(is_idr(&frame), "a new guard starts a fresh IDR");
    assert_eq!(magenta_pixels(&rgb), 0, "a display guard hides the whole display");
    assert!(dark_share(&rgb, 1280, (0, 0, 1280, 720)) > 0.9);
    selecting.release_at(Instant::now() - crate::privacy::GUARD_LINGER);

    let (x0, y0, x1, y1) = blocks[0];
    let (w, h) = (source.0 as f64, source.1 as f64);
    let area = NormalizedRect::new(x0 as f64 / w, y0 as f64 / h, (x1 - x0) as f64 / w, (y1 - y0) as f64 / h).unwrap();
    let border = provider.policy().guard(&display, area, "").unwrap();
    let (frame, rgb) = next();
    assert!(is_idr(&frame));
    assert!(dark_share(&rgb, 1280, blocks[0]) > 0.95, "an area guard hides its area");
    assert!(magenta_pixels(&rgb) > 0, "and nothing else");
    let ended = Instant::now();
    border.release_at(ended);
    let (_, rgb) = next();
    assert!(dark_share(&rgb, 1280, blocks[0]) > 0.95, "a guard lingers past its end for frames still in flight");
    let left = (ended + crate::privacy::GUARD_LINGER).saturating_duration_since(Instant::now());
    std::thread::sleep(left + Duration::from_millis(20));
    let (_, rgb) = next();
    assert!(dark_share(&rgb, 1280, blocks[0]) < 0.5, "the area shows again once the guard is gone");
    assert!(provider.policy().load().policy().regions.is_empty(), "guards never touch the policy");
}

#[test]
fn screen_lock_forces_a_blank_idr_and_resume_discards_retained_pixels() {
    let source = (640, 360);
    let mut policy = PrivacyPolicy::default();
    policy.shields.blank_on_screen_lock = true;
    let provider = provider(policy);
    let handle = provider.policy();
    let health = provider.health();
    let received = ReceivedAt::default();
    let frames = vec![with_blocks(source, &blocks(source)); 6];
    let mut capturer = receiving_capturer(source, 640, FPS, frames, &received, &Arc::default());
    capturer.set_privacy(Arc::clone(&provider));
    let mut decoder = Decoder::new().unwrap();

    handle.publish_lock(Instant::now(), Ok(false));
    provider.check_shields().unwrap();
    let clear = capturer.capture_and_encode().unwrap();
    assert!(magenta_pixels(&decode(&mut decoder, &clear)) > 0);
    health.record_keyframe_written(clear.protect_epoch);

    handle.publish_lock(Instant::now(), Ok(true));
    assert!(health.protect_epoch() > clear.protect_epoch);
    let locked = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&locked));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &locked)), 0);
    assert!(health.frame_mask().unwrap().mask.is_full());
    health.record_keyframe_written(locked.protect_epoch);

    *received.lock().unwrap() = Some(Instant::now());
    handle.publish_lock(Instant::now(), Ok(false));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap())), 0);
    handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap())), 0);
    *received.lock().unwrap() = None;
    assert!(magenta_pixels(&decode(&mut decoder, &capturer.capture_and_encode().unwrap())) > 0);

    handle.publish_lock(Instant::now(), Err(SourceFault::Failed));
    let failed = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&failed));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &failed)), 0);
    assert_eq!(health.fail_closed(), Some(Unavailable { source: MaskSource::LockState, fault: SourceFault::Failed }));
}

#[test]
fn failed_window_source_streams_black_idrs_until_it_recovers() {
    let source = (1280, 720);
    let blocks = blocks(source);
    let windows = Windows::default();
    windows.fail();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer = windows.masked(source, 1280, vec![with_blocks(source, &blocks); 4], &provider);
    let mut decoder = Decoder::new().unwrap();

    let failed = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&failed));
    let rgb = decode(&mut decoder, &failed);
    assert_eq!(magenta_pixels(&rgb), 0);
    assert!(dark_share(&rgb, 1280, (0, 0, 1280, 720)) > 0.9);
    assert!(rgb.as_chunks::<3>().0.iter().filter(|pixel| pixel.iter().all(|&c| c > 160)).count() > 100);
    assert_eq!(health.fail_closed(), Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Failed }));
    health.record_keyframe_written(failed.protect_epoch);

    let still = capturer.capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &still)), 0);
    assert!(health.frame_mask().unwrap().mask.is_full());

    let serial = windows.show(&blocks);
    let recovered = capturer.capture_and_encode().unwrap();
    assert!(!recovered.is_keyframe, "recovery reveals and needs no IDR");
    assert_eq!(magenta_pixels(&decode(&mut decoder, &recovered)), 0);
    assert_eq!(health.fail_closed(), None);
    let mask = health.frame_mask().unwrap();
    assert_eq!(mask.snapshot_serial, Some(serial));
    assert!(mask.masks_point(200.0, 150.0) && !mask.masks_point(400.0, 150.0));
}

#[test]
fn a_new_mask_stage_clears_the_failure_an_earlier_one_left() {
    let source = (640, 360);
    let blocks = blocks(source);
    let windows = Windows::default();
    windows.fail();
    let provider = windows.provider(deny_vault());
    windows.masked(source, 640, vec![with_blocks(source, &blocks)], &provider).capture_and_encode().unwrap();
    assert!(provider.health().fail_closed().is_some());

    windows.show(&blocks);
    let frame =
        windows.masked(source, 640, vec![with_blocks(source, &blocks)], &provider).capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut Decoder::new().unwrap(), &frame)), 0);
    assert_eq!(provider.health().fail_closed(), None);
}

#[test]
fn missing_or_stale_window_sources_fail_closed() {
    let source = (640, 360);
    let blocks = blocks(source);
    let missing = provider(deny_vault());
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks)], &missing);
    let rgb = decode(&mut Decoder::new().unwrap(), &capturer.capture_and_encode().unwrap());
    assert_eq!(magenta_pixels(&rgb), 0);
    assert_eq!(
        missing.health().fail_closed(),
        Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Missing })
    );

    let windows = Windows::default();
    let at = windows.arrive();
    windows.publish(at - Duration::from_secs(2), &[]);
    windows.publish(at + Windows::READ_GAP, &[]);
    let stale = windows.provider(deny_vault());
    let mut capturer = windows.masked(source, 640, vec![with_blocks(source, &blocks)], &stale);
    let rgb = decode(&mut Decoder::new().unwrap(), &capturer.capture_and_encode().unwrap());
    assert_eq!(magenta_pixels(&rgb), 0);
    assert_eq!(
        stale.health().fail_closed(),
        Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale })
    );
}

#[test]
fn a_window_starting_to_match_raises_the_epoch_from_the_masker() {
    let source = (1280, 720);
    let blocks = blocks(source);
    let windows = Windows::default();
    windows.show(&[]);
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer = windows.masked(source, 1280, vec![with_blocks(source, &blocks); 3], &provider);
    let mut decoder = Decoder::new().unwrap();

    let open = capturer.capture_and_encode().unwrap();
    assert!(magenta_pixels(&decode(&mut decoder, &open)) > 0);
    assert_eq!((open.protect_epoch, health.protect_epoch()), (0, 0));
    health.record_keyframe_written(0);

    windows.show(&blocks);
    let hidden = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&hidden));
    assert_eq!((hidden.protect_epoch, health.protect_epoch()), (1, 1));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &hidden)), 0);
    health.record_keyframe_written(1);

    windows.show(&blocks);
    let steady = capturer.capture_and_encode().unwrap();
    assert!(!steady.is_keyframe);
    assert_eq!(steady.protect_epoch, 1);
}

#[test]
fn moving_a_protected_window_forces_no_idr_and_a_new_window_does() {
    let source = (1280, 720);
    let [first, second, ..] = blocks(source);
    let moved = (first.0 + 40, first.1 + 30, first.2 + 40, first.3 + 30);
    let windows = Windows::default();
    windows.show(&[first]);
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let frames =
        vec![with_blocks(source, &[first]), with_blocks(source, &[moved]), with_blocks(source, &[moved, second])];
    let mut capturer = windows.masked(source, 1280, frames, &provider);
    let mut decoder = Decoder::new().unwrap();

    let open = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&open));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &open)), 0);
    health.record_keyframe_written(open.protect_epoch);

    windows.show(&[moved]);
    let dragged = capturer.capture_and_encode().unwrap();
    assert!(!dragged.is_keyframe);
    assert_eq!((dragged.protect_epoch, health.protect_epoch()), (open.protect_epoch, open.protect_epoch));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &dragged)), 0);

    windows.show(&[moved, second]);
    let opened = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&opened));
    assert_eq!(opened.protect_epoch, open.protect_epoch + 1);
    assert_eq!(magenta_pixels(&decode(&mut decoder, &opened)), 0);
}

#[test]
fn a_masker_fault_encodes_nothing() {
    let source = (640, 360);
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy { regions: exclusions(source, &blocks), ..PrivacyPolicy::default() });
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks)], &provider);
    capturer.display.width = 0;
    assert!(matches!(capturer.capture_and_encode(), Err(PlatformError::Capture(_))));
    assert_eq!(capturer.frame_index, 0);
    assert!(provider.health().frame_mask().is_none());
}

#[test]
fn nothing_active_encodes_exactly_like_no_provider_and_forces_no_idr() {
    let source = (640, 360);
    let frames = || (0..10).map(|index| with_blocks(source, &[(index * 20, 40, index * 20 + 64, 120)])).collect();
    let mut inactive = PrivacyPolicy::default();
    inactive.input_gates.confirm_on_app_switch = true;
    for policy in [PrivacyPolicy::default(), inactive] {
        let provider = provider(policy);
        let mut plain = capturer(source, 640, frames());
        let mut masked = masked(source, 640, frames(), &provider);
        let mut published = None;
        for index in 0..10 {
            let (expected, actual) = (plain.capture_and_encode().unwrap(), masked.capture_and_encode().unwrap());
            assert_eq!(actual.annex_b, expected.annex_b, "frame {index}");
            assert_eq!(actual.is_keyframe, index % 8 == 0, "frame {index}");
            assert_eq!(actual.protect_epoch, 0);
            let mask = provider.health().frame_mask().unwrap();
            assert!(mask.mask.is_empty() && mask.protect_epoch == 0, "frame {index}");
            assert!(Arc::ptr_eq(published.get_or_insert_with(|| Arc::clone(&mask)), &mask), "frame {index}");
        }
        assert_eq!(provider.health().fail_closed(), None);
    }
}

#[test]
fn frame_mask_follows_the_last_encoded_frame() {
    let source = (640, 360);
    let blocks = blocks(source);
    let provider = provider(PrivacyPolicy { regions: exclusions(source, &blocks[..1]), ..PrivacyPolicy::default() });
    let health = provider.health();
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks); 4], &provider);

    let frame = capturer.capture_and_encode().unwrap();
    let mask = health.frame_mask().unwrap();
    assert_eq!((mask.protect_epoch, mask.revision), (frame.protect_epoch, provider.policy().load().revision()));
    assert!(mask.masks_point(150.0, 100.0) && !mask.masks_point(500.0, 300.0));
    assert!(!mask.mask.exclusions().is_empty());

    provider.policy().update(PolicyEdit::RemoveRegion("z0".into()), PolicyOrigin::Profile).unwrap();
    capturer.capture_and_encode().unwrap();
    let cleared = health.frame_mask().unwrap();
    assert!(cleared.mask.is_empty());
    capturer.capture_and_encode().unwrap();
    assert!(Arc::ptr_eq(&cleared, &health.frame_mask().unwrap()), "an unchanged frame keeps its mask");

    let revision = provider.policy().update(PolicyEdit::SetMaskStyle(MaskStyle::SolidBlack), PolicyOrigin::Profile);
    capturer.capture_and_encode().unwrap();
    let restyled = health.frame_mask().unwrap();
    assert_eq!(Ok(restyled.revision), revision);
    assert!(restyled.mask.is_empty() && !Arc::ptr_eq(&cleared, &restyled));
}

#[test]
fn a_window_that_moved_after_its_pixels_were_captured_masks_the_whole_frame() {
    let source = (1280, 720);
    let [old, new, ..] = blocks(source);
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer =
        windows.masked(source, 1280, vec![with_blocks(source, &[old]), with_blocks(source, &[new])], &provider);
    let mut decoder = Decoder::new().unwrap();

    let at = windows.arrive();
    windows.publish(at - Windows::READ_GAP, &[old]);
    let latest = windows.publish(at + Windows::READ_GAP, &[new]);
    let moving = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&moving));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &moving)), 0, "the window's old position must not show");
    let mask = health.frame_mask().unwrap();
    assert!(mask.mask.is_full() && mask.snapshot_serial == Some(latest));
    assert_eq!(health.fail_closed(), None, "a moving window masks the frame without failing closed");
    health.record_keyframe_written(moving.protect_epoch);

    windows.show(&[new]);
    let settled = capturer.capture_and_encode().unwrap();
    assert!(!settled.is_keyframe, "the mask shrinks back to the window, which reveals");
    assert_eq!(magenta_pixels(&decode(&mut decoder, &settled)), 0);
    let mask = health.frame_mask().unwrap();
    assert!(!mask.mask.is_full() && mask.masks_point(new.0 as f64 + 8.0, new.1 as f64 + 8.0));
    assert!(!mask.masks_point(old.0 as f64 + 8.0, old.1 as f64 + 8.0));
}

#[test]
fn no_window_snapshot_after_the_pixels_fails_closed_as_stale() {
    let source = (640, 360);
    let blocks = blocks(source);
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let mut capturer = windows.masked(source, 640, vec![with_blocks(source, &blocks)], &provider);
    let received = Instant::now();
    *windows.received.lock().unwrap() = Some(received);
    windows.publish(received - Windows::READ_GAP, &blocks);

    let frame = capturer.capture_and_encode().unwrap();
    assert!(received.elapsed() >= staleness_limit(FPS), "the masker waits one staleness limit for a reading");
    let rgb = decode(&mut Decoder::new().unwrap(), &frame);
    assert_eq!(magenta_pixels(&rgb), 0);
    assert!(dark_share(&rgb, 640, (0, 0, 640, 360)) > 0.9);
    assert_eq!(
        provider.health().fail_closed(),
        Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale })
    );
}

#[test]
fn a_reused_static_buffer_keeps_its_mask_after_the_history_drops_its_readings() {
    let source = (640, 360);
    let blocks = blocks(source);
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer = windows.masked(source, 640, vec![with_blocks(source, &blocks); 3], &provider);
    let mut decoder = Decoder::new().unwrap();

    let at = windows.arrive();
    windows.publish(at - Windows::READ_GAP, &blocks);
    let serial = windows.publish(at + Windows::READ_GAP, &blocks);
    let first = capturer.capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &first)), 0);
    health.record_keyframe_written(first.protect_epoch);

    for offset in 1..=600 {
        windows.publish(at + Duration::from_secs(1) + Duration::from_micros(offset), &blocks);
    }
    for index in 1..3 {
        let reused = capturer.capture_and_encode().unwrap();
        assert!(!reused.is_keyframe, "reuse {index}");
        assert_eq!(magenta_pixels(&decode(&mut decoder, &reused)), 0, "reuse {index}");
        assert_eq!(health.fail_closed(), None, "reuse {index}");
        let mask = health.frame_mask().unwrap();
        assert!(!mask.mask.is_full() && mask.snapshot_serial == Some(serial), "reuse {index}");
    }

    windows.masked(source, 640, vec![with_blocks(source, &blocks)], &provider).capture_and_encode().unwrap();
    assert_eq!(
        health.fail_closed(),
        Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale }),
        "without the kept bracket the dropped readings fail closed"
    );
}

#[test]
fn an_allow_rule_that_lapses_while_the_masker_waits_for_a_snapshot_no_longer_shows_its_window() {
    let source = (640, 360);
    let blocks = blocks(source);
    let windows = Windows::default();
    let received = Instant::now();
    let provider =
        windows.provider(PrivacyPolicy { app_policy_mode: AppPolicyMode::Allowlist, ..PrivacyPolicy::default() });
    let allow = AppRule {
        enabled: true,
        id: "vault".into(),
        label: "Vault".into(),
        mode: RuleMode::Allow,
        matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
        scope: RuleScope::TemporaryUntil(received + Duration::from_millis(100)),
    };
    provider.policy().update(PolicyEdit::AddAppRule(allow), PolicyOrigin::Session).unwrap();
    let mut capturer =
        receiving_capturer(source, 640, 1, vec![with_blocks(source, &blocks)], &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    *windows.received.lock().unwrap() = Some(received);
    windows.publish(received - Windows::READ_GAP, &blocks);

    let tracker = {
        let publisher = windows.publisher.clone();
        let blocks = blocks.to_vec();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            let windows = Windows { publisher, ..Windows::default() };
            windows.publish(received + Windows::READ_GAP, &blocks)
        })
    };
    let frame = capturer.capture_and_encode().unwrap();
    let serial = tracker.join().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut Decoder::new().unwrap(), &frame)), 0, "the rule lapsed before the encode");
    assert_eq!(provider.health().fail_closed(), None, "the closing reading arrived within the limit");
    assert_eq!(provider.health().frame_mask().unwrap().snapshot_serial, Some(serial));
}

/// Publishes `blocks` from the tracker until two staleness limits at `fps` have passed since
/// `received`, so a retained buffer that arrived then can be bracketed later.
fn keep_showing(windows: &Windows, received: Instant, fps: u32, blocks: &[Block]) {
    let settle = staleness_limit(fps) * 2 + Duration::from_millis(100);
    while received.elapsed() < settle {
        windows.publish(Instant::now(), blocks);
        std::thread::sleep(Duration::from_millis(20));
    }
    windows.publish(Instant::now(), blocks);
}

#[test]
fn a_static_buffer_that_caught_a_window_moving_masks_it_again_once_it_settles() {
    let source = (640, 360);
    let [old, new, ..] = blocks(source);
    let fps = 8;
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer =
        receiving_capturer(source, 640, fps, vec![with_blocks(source, &[new]); 3], &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    let mut decoder = Decoder::new().unwrap();
    let received = Instant::now();
    *windows.received.lock().unwrap() = Some(received);
    windows.publish(received - Windows::READ_GAP, &[old]);
    windows.publish(received + Windows::READ_GAP, &[new]);

    let moving = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&moving));
    assert_eq!(magenta_pixels(&decode(&mut decoder, &moving)), 0);
    assert!(health.frame_mask().unwrap().mask.is_full());
    health.record_keyframe_written(moving.protect_epoch);

    keep_showing(&windows, received, fps, &[new]);
    for index in 1..3 {
        let settled = capturer.capture_and_encode().unwrap();
        assert!(!settled.is_keyframe, "reuse {index}: the mask shrinks back to the window, which reveals");
        assert_eq!(magenta_pixels(&decode(&mut decoder, &settled)), 0, "reuse {index}");
        let mask = health.frame_mask().unwrap();
        assert!(!mask.mask.is_full(), "reuse {index}: the static screen leaves the curtain");
        assert!(mask.masks_point(new.0 as f64 + 8.0, new.1 as f64 + 8.0), "reuse {index}");
        assert!(!mask.masks_point(old.0 as f64 + 8.0, old.1 as f64 + 8.0), "reuse {index}");
        assert_eq!(health.fail_closed(), None, "reuse {index}");
    }
}

#[test]
fn a_static_buffer_stays_covered_while_a_later_buffer_was_dropped() {
    let source = (640, 360);
    let [old, new, ..] = blocks(source);
    let fps = 8;
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let frames = vec![with_blocks(source, &[old]); 2];
    let mut capturer = receiving_capturer(source, 640, fps, frames, &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    let mut decoder = Decoder::new().unwrap();
    let received = Instant::now();
    *windows.received.lock().unwrap() = Some(received);
    windows.publish(received - Windows::READ_GAP, &[old]);
    windows.publish(received + Windows::READ_GAP, &[new]);

    let moving = capturer.capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &moving)), 0);
    health.record_keyframe_written(moving.protect_epoch);

    windows.newest.store(false, Ordering::SeqCst);
    keep_showing(&windows, received, fps, &[new]);
    let reused = capturer.capture_and_encode().unwrap();
    assert_eq!(
        magenta_pixels(&decode(&mut decoder, &reused)),
        0,
        "the kept pixels still show the window at its old bounds"
    );
    assert!(health.frame_mask().unwrap().mask.is_full());
}

#[test]
fn a_static_buffer_whose_snapshots_failed_recovers_once_the_tracker_reads_again() {
    let source = (640, 360);
    let blocks = blocks(source);
    let fps = 8;
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer =
        receiving_capturer(source, 640, fps, vec![with_blocks(source, &blocks); 2], &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    let mut decoder = Decoder::new().unwrap();
    let received = Instant::now();
    *windows.received.lock().unwrap() = Some(received);
    for taken_at in [received - Windows::READ_GAP, received + Windows::READ_GAP] {
        windows.publisher.publish_failure(taken_at, "query failed");
    }

    let failed = capturer.capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &failed)), 0);
    assert!(health.fail_closed().is_some());
    health.record_keyframe_written(failed.protect_epoch);

    keep_showing(&windows, received, fps, &blocks);
    let recovered = capturer.capture_and_encode().unwrap();
    assert_eq!(magenta_pixels(&decode(&mut decoder, &recovered)), 0);
    assert_eq!(health.fail_closed(), None, "the static screen recovers without a new buffer");
    assert!(!health.frame_mask().unwrap().mask.is_full());
}

#[test]
fn a_tracker_failure_after_a_moving_window_curtain_encodes_an_idr() {
    let source = (640, 360);
    let [old, new, ..] = blocks(source);
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer = windows.masked(source, 640, vec![with_blocks(source, &[new]); 2], &provider);

    let at = windows.arrive();
    windows.publish(at - Windows::READ_GAP, &[old]);
    windows.publish(at + Windows::READ_GAP, &[new]);
    let moving = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&moving) && health.frame_mask().unwrap().mask.is_full());
    health.record_keyframe_written(moving.protect_epoch);

    windows.fail();
    let failed = capturer.capture_and_encode().unwrap();
    assert!(is_idr(&failed), "entering a source failure encodes its curtain as an IDR");
    assert!(failed.protect_epoch > moving.protect_epoch);
    assert!(health.fail_closed().is_some());
}

#[test]
fn a_cancel_while_waiting_for_a_window_snapshot_returns_promptly() {
    let source = (640, 360);
    let blocks = blocks(source);
    let windows = Windows::default();
    let provider = windows.provider(deny_vault());
    let mut capturer =
        receiving_capturer(source, 640, 1, vec![with_blocks(source, &blocks)], &windows.received, &windows.newest);
    capturer.set_privacy(Arc::clone(&provider));
    let received = Instant::now();
    *windows.received.lock().unwrap() = Some(received);
    windows.publish(received - Windows::READ_GAP, &blocks);

    let cancel = Arc::new(AtomicBool::new(false));
    let canceller = {
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel.store(true, Ordering::Release);
        })
    };
    let result = capturer.capture_and_encode_cancellable(Some(&cancel));
    canceller.join().unwrap();
    assert!(matches!(result, Err(PlatformError::Capture(_))), "{result:?}");
    assert!(received.elapsed() < staleness_limit(1) / 2, "the wait stops at the cancel");
    assert_eq!(capturer.frame_index, 0);
    assert!(provider.health().frame_mask().is_none());
    assert_eq!(provider.health().fail_closed(), None);
}

mod lens {
    use super::*;
    use crate::display::PictureSize;
    use crate::lens::{LensPause, LensScope, LensSlot, LensTarget};
    use crate::window_tracking::ShownWorkspace;

    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const EDITOR: &str = "org.example.Editor";
    const VAULT: &str = "org.example.Vault";

    type Rect = (i32, i32, u32, u32);

    fn window(id: u64, app: &str, (x, y, width, height): Rect) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app.into()),
            bounds: WindowRect::new(x, y, width, height),
            z_index: id as u32,
            is_visible: true,
            ..WindowInfo::default()
        }
    }

    fn rect((x, y, width, height): Rect) -> WindowRect {
        WindowRect::new(x, y, width, height)
    }

    /// A frame of a `source`-pixel display whose desktop points are `scale` source pixels wide,
    /// magenta wherever `magenta` holds a desktop point and green where `green` does.
    fn desktop(source: (usize, usize), scale: usize, magenta: &[Rect], green: &[Rect]) -> Vec<u8> {
        let inside = |rects: &[Rect], x: usize, y: usize| {
            let (x, y) = ((x / scale) as i32, (y / scale) as i32);
            rects.iter().any(|&r| rect(r).contains(x, y))
        };
        let mut rgba = paint_frame(source, |x, y| inside(magenta, x, y));
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if inside(green, index % source.0, index / source.0) {
                *pixel = GREEN;
            }
        }
        rgba
    }

    struct Lensed {
        windows: Windows,
        provider: Arc<PrivacyMaskProvider>,
        slot: Arc<LensSlot>,
        capturer: H264ScreenCapturer,
        decoder: Decoder,
    }

    impl Lensed {
        /// A lensed capturer of a display `logical` desktop units wide whose frames are `source`.
        fn new(logical: (u32, u32), source: (usize, usize), frames: Vec<Vec<u8>>) -> Self {
            Self::new_with_max_width(logical, source, source.0 as u32, frames)
        }

        fn new_with_max_width(
            logical: (u32, u32),
            source: (usize, usize),
            max_width: u32,
            frames: Vec<Vec<u8>>,
        ) -> Self {
            let windows = Windows::default();
            let provider = windows.provider(PrivacyPolicy::default());
            let display = DisplayInfo { width: logical.0, height: logical.1, ..display(source) };
            Self::with_max_width(windows, provider, display, source, max_width, frames)
        }

        fn with(
            windows: Windows,
            provider: Arc<PrivacyMaskProvider>,
            display: DisplayInfo,
            source: (usize, usize),
            frames: Vec<Vec<u8>>,
        ) -> Self {
            Self::with_max_width(windows, provider, display, source, source.0 as u32, frames)
        }

        fn with_max_width(
            windows: Windows,
            provider: Arc<PrivacyMaskProvider>,
            display: DisplayInfo,
            source: (usize, usize),
            max_width: u32,
            frames: Vec<Vec<u8>>,
        ) -> Self {
            let frames = frames
                .into_iter()
                .map(|rgba| {
                    Ok(CapturedFrame { width: source.0, height: source.1, rgba, updated_display: None, generation: 0 })
                })
                .collect();
            let backend = MockBackend::new(frames, Arc::default()).receiving(&windows.received, &windows.newest);
            let opened = OpenedBackend {
                backend: Box::new(backend),
                display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (source.0 as u32, source.1 as u32),
            };
            let mut capturer = H264ScreenCapturer::from_opened(opened, max_width, FPS).unwrap();
            capturer.set_privacy(Arc::clone(&provider));
            let slot = Arc::new(LensSlot::default());
            capturer.set_lens(Arc::clone(&slot));
            Self { windows, provider, slot, capturer, decoder: Decoder::new().unwrap() }
        }

        fn show(&self, scope: impl Into<LensScope>, on: Rect) {
            let size = self.capturer.lens_frame_size(rect(on)).unwrap();
            self.slot.show(scope, rect(on), size).unwrap();
        }

        fn frame(&mut self, windows: &[WindowInfo]) -> (EncodedVideoFrame, Vec<u8>) {
            self.windows.show_windows(windows);
            let frame = self.capturer.capture_and_encode().unwrap();
            let rgb = decode(&mut self.decoder, &frame);
            (frame, rgb)
        }
    }

    fn green_share(rgb: &[u8], width: usize, (x0, y0, x1, y1): Block) -> f64 {
        let green = (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (y * width + x) * 3))
            .filter(|&index| rgb[index + 1] > 200 && rgb[index] < 60 && rgb[index + 2] < 60)
            .count();
        green as f64 / ((x1 - x0) * (y1 - y0)) as f64
    }

    #[test]
    fn a_window_lens_crops_to_its_window_and_masks_a_foreign_window_over_it() {
        let editor = (200, 120, 640, 400);
        let vault = (600, 300, 300, 150);
        let marker = (220, 140, 40, 40);
        for (scale, logical, source) in [(1, (1280, 720), (1280, 720)), (2, (640, 360), (1280, 720))] {
            let down = |(x, y, w, h): Rect| (x / scale as i32, y / scale as i32, w / scale as u32, h / scale as u32);
            let frames = vec![desktop(source, scale, &[down(vault), (1000, 600, 40, 40)], &[down(marker)]); 2];
            let mut lensed = Lensed::new(logical, source, frames);
            let below = window(3, "org.example.Browser", (0, 0, logical.0, logical.1));
            let shown = [window(1, VAULT, down(vault)), window(2, EDITOR, down(editor)), below];
            lensed.show(LensTarget::Window(WindowId(2)), down(editor));

            let (frame, rgb) = lensed.frame(&shown);
            assert_eq!((frame.width, frame.height), (640, 400), "scale {scale}: the lens's encoded size");
            assert_eq!(magenta_pixels(&rgb), 0, "scale {scale}: the foreign window and the desktop stay hidden");
            assert!(dark_share(&rgb, 640, (404, 184, 636, 326)) > 0.95, "scale {scale}: the overlap is masked");
            assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95, "scale {scale}: the crop starts at the window");
            assert!(
                dark_share(&rgb, 640, (80, 80, 380, 380)) < 0.01,
                "scale {scale}: the window shows over the browser below it, as trackers report windows"
            );
            assert_eq!(lensed.provider.health().fail_closed(), None);

            let mask = lensed.provider.health().frame_mask().unwrap();
            let at = |x: i32, y: i32| mask.masks_point(f64::from(x) / scale as f64, f64::from(y) / scale as f64);
            assert!(at(700, 400), "scale {scale}: the gate reads the overlap as masked");
            assert!(!at(300, 300), "scale {scale}: and the lensed window as shown");
            let (x, y, ..) = down(editor);
            assert_eq!(
                lensed.capturer.resolve_encoded_point(1.0, 1.0),
                (x + 1, y + 1),
                "scale {scale}: a pixel, never a fraction"
            );

            lensed.slot.clear();
            let (frame, rgb) = lensed.frame(&shown);
            assert_eq!((frame.width, frame.height), (1280, 720), "scale {scale}: no lens streams the display");
            assert!(magenta_pixels(&rgb) > 0, "scale {scale}");
        }
    }

    #[test]
    fn each_frame_mask_names_the_lens_revision_it_was_cropped_for() {
        let source = (1280, 720);
        let editor = (200, 120, 640, 400);
        let frames = vec![desktop(source, 1, &[], &[(220, 140, 40, 40)]); 3];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let shown = [window(2, EDITOR, editor)];
        let revision = |lensed: &Lensed| lensed.slot.load().map(|lens| lens.revision());

        lensed.show(LensTarget::Window(WindowId(2)), editor);
        lensed.frame(&shown);
        let first = lensed.provider.health().frame_mask().unwrap();
        assert_eq!(first.lens_revision, revision(&lensed));

        lensed.show(LensTarget::Window(WindowId(2)), editor);
        lensed.capturer.capture_and_encode().unwrap();
        let again = lensed.provider.health().frame_mask().unwrap();
        assert_eq!(
            (again.revision, again.protect_epoch, again.snapshot_serial, again.area, &again.mask),
            (first.revision, first.protect_epoch, first.snapshot_serial, first.area, &first.mask)
        );
        assert_eq!(again.lens_revision, revision(&lensed), "the same pixels under a new lens revision are a new mask");
        assert_ne!(again.lens_revision, first.lens_revision);

        lensed.slot.clear();
        lensed.frame(&shown);
        assert_eq!(lensed.provider.health().frame_mask().unwrap().lens_revision, None);
    }

    #[test]
    fn a_foreign_window_dragged_across_the_lens_masks_the_lens_until_it_settles() {
        let source = (1280, 720);
        let editor = (200, 120, 640, 400);
        let marker = (220, 140, 40, 40);
        let (before, between, after) = ((0, 200, 150, 100), (450, 250, 150, 100), (900, 200, 150, 100));
        let frames = vec![
            desktop(source, 1, &[between], &[marker]),
            desktop(source, 1, &[after], &[marker]),
            desktop(source, 1, &[after], &[marker]),
        ];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        lensed.show(LensTarget::Window(WindowId(2)), editor);
        let windows = |vault| vec![window(1, VAULT, vault), window(2, EDITOR, editor)];

        let at = lensed.windows.arrive();
        lensed.windows.publish_windows(at - Windows::READ_GAP, windows(before));
        lensed.windows.publish_windows(at + Windows::READ_GAP, windows(after));
        let frame = lensed.capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut lensed.decoder, &frame);
        assert_eq!(magenta_pixels(&rgb), 0, "the pixels caught the window between its two positions");
        assert!(dark_share(&rgb, 640, (0, 0, 640, 400)) > 0.97, "a window moving across the lens masks all of it");
        assert!(lensed.provider.health().frame_mask().unwrap().mask.is_full());
        assert_eq!(lensed.provider.health().fail_closed(), None);
        assert!(is_idr(&frame));

        let (_, rgb) = lensed.frame(&windows(after));
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95, "the lens shows again once the window settles");
        assert!(dark_share(&rgb, 640, (80, 80, 380, 380)) < 0.01);

        let at = lensed.windows.arrive();
        lensed.windows.publish_windows(at - Windows::READ_GAP, windows((400, 200, 300, 200)));
        lensed.windows.publish_windows(at + Windows::READ_GAP, windows((500, 200, 200, 200)));
        lensed.capturer.capture_and_encode().unwrap();
        let shrunk = lensed.provider.health().frame_mask().unwrap();
        assert!(shrunk.mask.is_full(), "a window resizing inside its first bounds is moving too");
    }

    #[test]
    fn the_sessions_annotation_overlay_over_the_lens_masks_nothing() {
        let source = (1280, 720);
        let editor = (200, 120, 640, 400);
        let frames = vec![desktop(source, 1, &[(1000, 600, 40, 40)], &[(220, 140, 40, 40)]); 2];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let link = crate::overlay::OverlayLink::new(PictureSize { width: 1280, height: 720 });
        lensed.capturer.set_desktop_overlay(link.clone());
        lensed.show(LensTarget::Window(WindowId(2)), editor);
        let overlay = WindowInfo {
            id: WindowId(77),
            bounds: rect((0, 0, 1280, 720)),
            z_index: 0,
            is_visible: true,
            is_override_redirect: true,
            ..WindowInfo::default()
        };
        let shown = [overlay, window(2, EDITOR, editor)];

        let (_, rgb) = lensed.frame(&shown);
        assert!(dark_share(&rgb, 640, (0, 0, 640, 400)) > 0.97, "an unknown window over the lens masks all of it");

        link.set_window(Some(77));
        let (_, rgb) = lensed.frame(&shown);
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95, "the overlay's own window hides nothing");
        assert!(dark_share(&rgb, 640, (80, 80, 380, 380)) < 0.01);
        assert_eq!(magenta_pixels(&rgb), 0);
    }

    #[test]
    fn the_x11_desktop_overlay_does_not_mask_unknown_window_or_allowlist_capture_with_or_without_lens() {
        use crate::privacy::{AutoShieldConfig, WindowScope};
        use crate::window_tracking::{KnownWindows, WindowSnapshot};

        let source = (1280, 720);
        let editor_rect = (200, 120, 640, 400);
        let green_marker = (220, 140, 40, 40);
        let impostor_rect = (520, 260, 240, 180);
        let magenta_marker = (560, 300, 80, 60);

        let editor = window(2, EDITOR, editor_rect);
        let overlay_like = |id, z_index, bounds| WindowInfo {
            id: WindowId(id),
            wm_class: Some("opendyv annotations".into()),
            wm_instance: Some("opendyv annotations".into()),
            title: Some("opendyv annotations".into()),
            bounds: rect(bounds),
            z_index,
            is_visible: true,
            is_override_redirect: true,
            ..WindowInfo::default()
        };
        let overlay = overlay_like(77, 0, (0, 0, 1280, 720));
        let impostor = overlay_like(88, 1, impostor_rect);
        let shown = [overlay, impostor, editor.clone()];

        let unknown_policy = PrivacyPolicy {
            shields: AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let allowlist_policy = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            app_rules: vec![AppRule {
                enabled: true,
                id: "allow-editor".into(),
                label: "Editor".into(),
                mode: RuleMode::Allow,
                matcher: AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };

        let known_editor = {
            let snap = WindowSnapshot::new(
                1,
                WindowQuery {
                    taken_at: Instant::now(),
                    capability: WindowTrackingCapability::Full,
                    windows: vec![editor.clone()],
                    shown_workspaces: Vec::new(),
                    focus_known: true,
                    popups_known: true,
                },
            )
            .unwrap();
            KnownWindows::seeded_from(&snap)
        };

        for (mode_name, policy, seed_known) in
            [("mask_unknown_windows", unknown_policy, true), ("allowlist", allowlist_policy, false)]
        {
            for lens_on in [false, true] {
                let frames = vec![desktop(source, 1, &[magenta_marker], &[green_marker]); 3];
                let windows = Windows::default();
                let provider = windows.provider(policy.clone());
                if seed_known {
                    provider.set_window_scope(WindowScope {
                        known_windows: known_editor.clone(),
                        ..WindowScope::default()
                    });
                }
                let mut lensed = Lensed::with(windows, provider, display(source), source, frames);
                let link = crate::overlay::OverlayLink::new(PictureSize { width: 1280, height: 720 });
                lensed.capturer.set_desktop_overlay(link.clone());
                if lens_on {
                    lensed.show(LensTarget::Window(WindowId(2)), editor_rect);
                }
                let (frame_w, green_box, impostor_box) = if lens_on {
                    (640, (24, 24, 56, 56), (324, 144, 556, 316))
                } else {
                    (1280, (224, 144, 256, 176), (524, 264, 756, 436))
                };

                // 1. Before recording overlay window id: overlay masks the whole frame.
                let (_, rgb) = lensed.frame(&shown);
                assert!(
                    dark_share(&rgb, frame_w, (0, 0, frame_w, if lens_on { 400 } else { 720 })) > 0.95,
                    "{mode_name} (lens={lens_on}): unrecorded overlay window masks capture"
                );
                assert_eq!(magenta_pixels(&rgb), 0);

                // 2. With exact overlay window id recorded: permitted editor shows, impostor stays masked.
                link.set_window(Some(77));
                let (_, rgb) = lensed.frame(&shown);
                assert!(
                    green_share(&rgb, frame_w, green_box) > 0.95,
                    "{mode_name} (lens={lens_on}): overlay must not mask permitted editor"
                );
                assert_eq!(
                    magenta_pixels(&rgb),
                    0,
                    "{mode_name} (lens={lens_on}): foreign window copying overlay class/name must stay masked"
                );
                assert!(
                    dark_share(&rgb, frame_w, impostor_box) > 0.95,
                    "{mode_name} (lens={lens_on}): foreign impostor area must be masked"
                );

                // 3. After overlay closes (window cleared): window id 77 is no longer exempt.
                link.set_window(None);
                let (_, rgb) = lensed.frame(&shown);
                assert!(
                    dark_share(&rgb, frame_w, (0, 0, frame_w, if lens_on { 400 } else { 720 })) > 0.95,
                    "{mode_name} (lens={lens_on}): clearing overlay window id revokes exemption"
                );
                assert_eq!(magenta_pixels(&rgb), 0);
            }
        }
    }

    #[test]
    fn the_desktop_overlay_draws_the_lens_picture_over_the_lens_rectangle() {
        use crate::overlay::OverlayArea;

        let source = (1280, 720);
        let (inside, shifted) = ((100, 60, 320, 200), (160, 90, 320, 180));
        let frames = vec![desktop(source, 1, &[], &[]); 4];
        let mut lensed = Lensed::new((640, 360), source, frames);
        let link = crate::overlay::OverlayLink::new(PictureSize { width: 640, height: 360 });
        lensed.capturer.set_desktop_overlay(link.clone());
        let area = |(x, y, width, height): Rect| OverlayArea {
            x: f64::from(x) / 640.0,
            y: f64::from(y) / 360.0,
            width: f64::from(width) / 640.0,
            height: f64::from(height) / 360.0,
        };
        lensed.show(LensTarget::Window(WindowId(2)), inside);
        lensed.frame(&[window(2, EDITOR, inside)]);
        assert_eq!(link.area(), Some(area(inside)));
        assert_eq!(link.picture(), (640, 400), "the overlay picture is the lens frame, not the display");

        lensed.frame(&[window(2, EDITOR, shifted)]);
        assert_eq!(link.area(), Some(area(shifted)), "the area follows the window");

        lensed.frame(&[WindowInfo { is_minimized: true, ..window(2, EDITOR, shifted) }]);
        assert!(lensed.lens().is_paused());
        let paused = if cfg!(windows) { OverlayArea::NOWHERE } else { area(shifted) };
        assert_eq!(link.area(), Some(paused), "a paused lens keeps the last place, and on Windows shows no drawing");

        lensed.slot.clear();
        lensed.frame(&[]);
        assert_eq!((link.area(), link.picture()), (None, (1280, 720)), "without a lens it covers the display");
    }

    #[test]
    fn an_app_lens_shows_the_apps_windows_and_its_dialogs_only_when_asked() {
        let source = (1280, 720);
        let (first, second) = ((200, 120, 400, 300), (700, 150, 300, 300));
        let dialog = (300, 200, 200, 100);
        let frames = vec![desktop(source, 1, &[dialog, (600, 120, 100, 400)], &[]); 2];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let shown = [
            WindowInfo { transient_for: Some(WindowId(2)), ..window(1, EDITOR, dialog) },
            window(2, EDITOR, first),
            window(3, EDITOR, second),
        ];
        let app = LensTarget::App(AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() });
        let across = (200, 120, 800, 330);
        lensed.show(app.clone(), across);
        let (frame, rgb) = lensed.frame(&shown);
        assert_eq!((frame.width, frame.height), (800, 330));
        assert_eq!(magenta_pixels(&rgb), 0, "the dialog and the desktop between the windows stay hidden");
        assert!(dark_share(&rgb, 800, (104, 84, 296, 176)) > 0.95, "the dialog is masked");
        assert!(dark_share(&rgb, 800, (404, 4, 496, 326)) > 0.95, "the desktop between the windows is masked");
        assert!(dark_share(&rgb, 800, (20, 200, 380, 290)) < 0.01, "the first window shows");
        assert!(dark_share(&rgb, 800, (520, 40, 780, 320)) < 0.01, "the second window shows");

        lensed.show(LensScope { target: app, children: true }, across);
        let (_, rgb) = lensed.frame(&shown);
        assert!(dark_share(&rgb, 800, (104, 84, 296, 176)) < 0.01, "an opted-in dialog shows");
        assert!(dark_share(&rgb, 800, (404, 4, 496, 326)) > 0.95, "the desktop between the windows stays hidden");
    }

    #[test]
    fn a_workspace_lens_shows_the_desktop_and_masks_windows_from_elsewhere() {
        let source = (1280, 720);
        let sticky = (500, 200, 200, 150);
        let frames = vec![desktop(source, 1, &[sticky], &[(20, 20, 40, 40)]); 3];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let on = |id, workspace: &str, bounds| WindowInfo {
            workspace: Some(workspace.into()),
            ..window(id, EDITOR, bounds)
        };
        let shown = [on(1, "9", sticky), on(2, "2", (100, 100, 300, 300))];
        lensed.show(LensTarget::Workspace("2".into()), (0, 0, 1280, 720));
        let output = |name: &str, bounds| ShownWorkspace { name: name.into(), bounds: rect(bounds) };
        let mut frame_on = |outputs: Vec<ShownWorkspace>| -> (EncodedVideoFrame, Vec<u8>) {
            let at = lensed.windows.arrive();
            for taken_at in [at - Windows::READ_GAP, at + Windows::READ_GAP] {
                lensed.windows.publish_query(WindowQuery {
                    taken_at,
                    capability: WindowTrackingCapability::Full,
                    windows: shown.to_vec(),
                    focus_known: true,
                    popups_known: true,
                    shown_workspaces: outputs.clone(),
                });
            }
            let frame = lensed.capturer.capture_and_encode().unwrap();
            let rgb = decode(&mut lensed.decoder, &frame);
            (frame, rgb)
        };
        let (_, rgb) = frame_on(vec![output("2", (0, 0, 1280, 720))]);
        assert_eq!(magenta_pixels(&rgb), 0);
        assert!(green_share(&rgb, 1280, (24, 24, 56, 56)) > 0.95, "bare desktop on the workspace shows");
        assert!(dark_share(&rgb, 1280, (504, 204, 696, 346)) > 0.95);

        let (frame, rgb) = frame_on(vec![output("3", (0, 0, 1280, 720))]);
        assert_eq!((frame.width, frame.height), (1280, 720));
        assert!(dark_share(&rgb, 1280, (0, 0, 1280, 720)) > 0.97, "another workspace's desktop never shows");
        assert_eq!(green_share(&rgb, 1280, (24, 24, 56, 56)), 0.0);
        assert_eq!(lensed.slot.load().unwrap().pause_reason(), Some(LensPause::WorkspaceHidden));
        assert!(is_idr(&frame));

        let (frame, rgb) = frame_on(vec![output("3", (0, 0, 640, 720)), output("2", (640, 0, 640, 720))]);
        assert_eq!((frame.width, frame.height), (640, 720), "the lens follows its workspace to the output it moved to");
        assert!(is_idr(&frame));
        assert_eq!(magenta_pixels(&rgb), 0);
        assert!(dark_share(&rgb, 640, (4, 204, 56, 346)) > 0.95, "the window from elsewhere stays masked");
        assert!(dark_share(&rgb, 640, (80, 400, 620, 700)) < 0.01, "the workspace's desktop shows");
        assert_eq!(lensed.slot.load().unwrap().transform().unwrap().rect(), rect((640, 0, 640, 720)));
    }

    #[test]
    fn a_lens_fails_closed_without_fresh_window_positions_and_never_shows_the_display() {
        let source = (1280, 720);
        let editor = (200, 120, 640, 400);
        let frames = vec![desktop(source, 1, &[(300, 200, 100, 100), (1000, 600, 40, 40)], &[]); 4];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        lensed.show(LensTarget::Window(WindowId(2)), editor);
        let all_dark = |rgb: &[u8], (width, height): (usize, usize)| dark_share(rgb, width, (0, 0, width, height));

        lensed.windows.fail();
        let frame = lensed.capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut lensed.decoder, &frame);
        assert_eq!((frame.width, frame.height), (640, 400));
        assert!(all_dark(&rgb, (640, 400)) > 0.97, "a failed tracker curtains the lens");
        assert!(frame.fail_closed.is_some());
        assert!(is_idr(&frame));

        let received = Instant::now();
        *lensed.windows.received.lock().unwrap() = Some(received);
        lensed.windows.publish_windows(received - Windows::READ_GAP, vec![window(2, EDITOR, editor)]);
        let frame = lensed.capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut lensed.decoder, &frame);
        assert!(all_dark(&rgb, (640, 400)) > 0.97, "no snapshot after the pixels curtains the lens");
        assert_eq!(frame.fail_closed, Some(Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale }));

        let identity_only = [window(2, EDITOR, editor)];
        let at = lensed.windows.arrive();
        for taken_at in [at - Windows::READ_GAP, at + Windows::READ_GAP] {
            let query = WindowQuery {
                taken_at,
                capability: WindowTrackingCapability::IdentityOnly,
                windows: identity_only.to_vec(),
                focus_known: true,
                popups_known: true,
                shown_workspaces: Vec::new(),
            };
            lensed.windows.publisher.publish_query(query);
        }
        let frame = lensed.capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut lensed.decoder, &frame);
        assert!(all_dark(&rgb, (640, 400)) > 0.97, "a snapshot without positions curtains the lens");
        assert!(frame.fail_closed.is_some());

        let minimized = WindowInfo { is_minimized: true, ..window(2, EDITOR, editor) };
        let (frame, rgb) = lensed.frame(&[minimized]);
        assert_eq!(lensed.slot.load().unwrap().pause_reason(), Some(LensPause::Hidden));
        assert_eq!((frame.width, frame.height), (640, 400), "a paused lens keeps its size");
        assert!(all_dark(&rgb, (640, 400)) > 0.9, "and never widens to the display");
        assert_eq!(magenta_pixels(&rgb), 0);
    }

    fn ink_pixels(rgb: &[u8]) -> usize {
        rgb.as_chunks::<3>().0.iter().filter(|pixel| pixel.iter().all(|&channel| channel > 180)).count()
    }

    impl Lensed {
        /// A frame of `windows`, recorded as sent the way the session's send path records a
        /// written keyframe, so the masker forces no IDR of its own.
        fn sent_frame(&mut self, windows: &[WindowInfo]) -> (EncodedVideoFrame, Vec<u8>) {
            let (frame, rgb) = self.frame(windows);
            if frame.is_keyframe {
                self.provider.health().record_keyframe_written(frame.protect_epoch);
            }
            (frame, rgb)
        }

        fn lens(&self) -> Arc<crate::lens::Lens> {
            self.slot.load().expect("a lens")
        }
    }

    #[test]
    fn a_moved_or_resized_window_reshapes_the_lens_with_an_idr_and_remaps_its_coordinates() {
        let source = (1280, 720);
        let (first, moved, resized) = ((200, 120, 640, 400), (500, 250, 640, 400), (100, 100, 800, 500));
        let marker = |(x, y, ..): Rect| (x + 20, y + 20, 40, 40);
        let foreign = (1100, 20, 100, 60);
        let frames = vec![
            desktop(source, 1, &[foreign], &[marker(first)]),
            desktop(source, 1, &[foreign], &[marker(first)]),
            desktop(source, 1, &[foreign], &[marker(moved)]),
            desktop(source, 1, &[foreign], &[marker(resized)]),
        ];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let editor = |bounds| [window(1, VAULT, foreign), window(2, EDITOR, bounds)];
        lensed.show(LensTarget::Window(WindowId(2)), first);

        let (frame, _) = lensed.sent_frame(&editor(first));
        let shown = lensed.lens();
        assert_eq!((frame.width, frame.height), (640, 400));
        let (frame, rgb) = lensed.sent_frame(&editor(first));
        assert!(!is_idr(&frame), "a lens that stays put streams P-frames");
        assert_eq!(lensed.lens().revision(), shown.revision(), "and keeps its revision");
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95);

        let (frame, rgb) = lensed.sent_frame(&editor(moved));
        let after_move = lensed.lens();
        assert!(after_move.revision() > shown.revision(), "a move swaps in a new revision");
        assert_eq!(after_move.transform().unwrap().rect(), rect(moved));
        assert_eq!((frame.width, frame.height), (640, 400), "a move keeps the encoded size");
        assert!(is_idr(&frame), "and starts the new lens on an IDR");
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95, "the crop follows the window");
        assert_eq!(magenta_pixels(&rgb), 0);
        assert_eq!(lensed.provider.health().frame_mask().unwrap().lens_revision, Some(after_move.revision()));
        assert_eq!(lensed.capturer.resolve_encoded_point(1.0, 1.0), (501, 251));
        assert_eq!(after_move.transform().unwrap().desktop_point(0.5, 0.5), Some((820, 450)));
        assert_eq!(after_move.transform().unwrap().desktop_point(40.0, 30.0), Some((540, 280)));

        let (frame, rgb) = lensed.sent_frame(&editor(resized));
        let after_resize = lensed.lens();
        assert!(after_resize.revision() > after_move.revision());
        assert_eq!(after_resize.transform().unwrap().rect(), rect(resized));
        assert_eq!((frame.width, frame.height), (800, 500), "a resize reconfigures the encoder");
        assert!(is_idr(&frame));
        assert!(green_share(&rgb, 800, (24, 24, 56, 56)) > 0.95);
        assert_eq!(lensed.provider.health().frame_mask().unwrap().lens_revision, Some(after_resize.revision()));
        assert_eq!(lensed.capturer.resolve_encoded_point(1.0, 1.0), (101, 101));
        assert_eq!(after_resize.transform().unwrap().desktop_point(0.5, 0.5), Some((500, 350)));
    }

    #[test]
    fn a_hidden_or_closed_target_pauses_the_lens_on_a_labeled_blank_idr_and_never_widens() {
        let source = (1280, 720);
        let (first, back) = ((200, 120, 640, 400), (400, 200, 640, 400));
        let marker = |(x, y, ..): Rect| (x + 20, y + 20, 40, 40);
        let elsewhere = [(0, 0, 1280, 60), (1000, 600, 200, 100)];
        let frames = [first, first, first, first, back, back, back]
            .into_iter()
            .map(|at| desktop(source, 1, &elsewhere, &[marker(at)]))
            .collect();
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let chat = window(5, "org.example.Chat", (0, 0, 1280, 720));
        let with = |editor: WindowInfo| [editor, chat.clone()];
        lensed.show(LensTarget::Window(WindowId(2)), first);
        lensed.sent_frame(&with(window(2, EDITOR, first)));
        let shown = lensed.lens();

        let mut pauses = Vec::new();
        for (editor, reason) in [
            (WindowInfo { is_minimized: true, ..window(2, EDITOR, first) }, LensPause::Hidden),
            (
                WindowInfo { is_visible: false, workspace: Some("4".into()), ..window(2, EDITOR, first) },
                LensPause::Hidden,
            ),
            (window(9, "org.example.Other", (1300, 0, 10, 10)), LensPause::Closed),
        ] {
            let before = lensed.lens();
            let (frame, rgb) = lensed.sent_frame(&with(editor));
            let paused = lensed.lens();
            assert_eq!(paused.pause_reason(), Some(reason));
            assert_eq!(
                (frame.width, frame.height),
                (640, 400),
                "{reason:?}: the paused lens never widens to the display"
            );
            assert_eq!(magenta_pixels(&rgb), 0, "{reason:?}");
            assert_eq!(green_share(&rgb, 640, (24, 24, 56, 56)), 0.0, "{reason:?}");
            assert!(dark_share(&rgb, 640, (0, 0, 640, 400)) > 0.9, "{reason:?}: a blank frame");
            assert!(ink_pixels(&rgb) > 100, "{reason:?}: labeled with why the lens paused");
            assert_eq!(lensed.provider.health().frame_mask().unwrap().lens_revision, None);
            assert_eq!(frame.fail_closed, None);
            assert!(paused.revision() >= before.revision());
            if paused.revision() != before.revision() {
                assert!(is_idr(&frame), "{reason:?}: each new pause starts on an IDR");
            }
            pauses.push(paused);
        }
        assert_eq!(pauses[0], pauses[1], "a target hidden for the same reason keeps its paused revision");

        let (frame, rgb) = lensed.sent_frame(&with(window(2, EDITOR, back)));
        let resumed = lensed.lens();
        assert!(resumed.revision() > pauses[2].revision() && resumed.revision() > shown.revision());
        assert_eq!(resumed.transform().unwrap().rect(), rect(back), "the lens resumes where its window came back");
        assert!(is_idr(&frame), "the lens resumes on an IDR");
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95);
        assert_eq!(lensed.provider.health().frame_mask().unwrap().lens_revision, Some(resumed.revision()));

        let (frame, rgb) = lensed.sent_frame(&with(window(2, EDITOR, (1280, 0, 640, 400))));
        assert_eq!(lensed.lens().pause_reason(), Some(LensPause::OffDisplay));
        assert_eq!((frame.width, frame.height), (640, 400));
        assert!(is_idr(&frame));
        assert!(dark_share(&rgb, 640, (0, 0, 640, 400)) > 0.9);

        lensed.windows.fail();
        let frame = lensed.capturer.capture_and_encode().unwrap();
        assert_eq!(
            lensed.lens().pause_reason(),
            Some(LensPause::OffDisplay),
            "a failed tracker never resumes the lens"
        );
        assert_eq!((frame.width, frame.height), (640, 400));

        lensed.windows.show_windows(&with(WindowInfo { is_minimized: true, ..window(2, EDITOR, back) }));
        assert!(lensed.capturer.capture_and_encode().is_err(), "the source has no frame left");
        assert_eq!(lensed.lens().pause_reason(), Some(LensPause::Hidden), "the lens follows before the source answers");
    }

    #[test]
    fn a_lens_without_a_mask_stage_or_with_an_unencodable_size_shows_nothing() {
        let source = (1280, 720);
        let frames = vec![desktop(source, 1, &[(0, 0, 1280, 720)], &[]); 2];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        lensed
            .slot
            .show(LensTarget::Window(WindowId(2)), rect((0, 0, 641, 401)), PictureSize { width: 641, height: 401 })
            .unwrap();
        lensed.windows.fail();
        let frame = lensed.capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut lensed.decoder, &frame);
        assert_eq!((frame.width, frame.height), (1280, 720), "an odd lens size keeps the encoder as it was");
        assert_eq!(magenta_pixels(&rgb), 0);

        let mut bare = capturer(source, 1280, vec![desktop(source, 1, &[], &[])]);
        bare.set_lens(Arc::clone(&lensed.slot));
        assert!(matches!(bare.capture_and_encode(), Err(PlatformError::Capture(_))));
    }

    #[test]
    fn a_lens_on_a_window_running_past_the_display_edge_shows_its_part_on_the_display() {
        let source = (1280, 720);
        let frames = vec![desktop(source, 1, &[], &[(1200, 600, 80, 120)]); 1];
        let mut lensed = Lensed::new((1280, 720), source, frames);
        let edge = (1200, 600, 160, 160);
        lensed.show(LensTarget::Window(WindowId(2)), edge);
        let (frame, rgb) = lensed.frame(&[window(2, EDITOR, edge)]);
        assert_eq!((frame.width, frame.height), (80, 120));
        assert!(green_share(&rgb, 80, (4, 4, 76, 116)) > 0.95);
        assert_eq!(lensed.slot.load().unwrap().transform().unwrap().rect(), rect((1200, 600, 80, 120)));
    }

    #[test]
    fn a_union_of_the_two_lens_positions_would_expose_out_of_target_pixels() {
        // Synthetic reproduction of the #410 geometry: moving from (120, 80, 640, 320) to
        // (420, 200, 768, 480) has union (120, 80, 1068, 600), which encodes to 480x270 at
        // --max-width 480 and includes pixels outside both real positions (both bare desktop and
        // any non-target window stacked below the target).
        let source = (1280, 720);
        let pos2 = (420, 200, 768, 480);
        let union = (120, 80, 1068, 600);
        let bare_desktop_leak = (160, 440, 200, 180);
        let lower_window_leak = (780, 90, 360, 100);
        let frames = vec![desktop(source, 1, &[bare_desktop_leak, lower_window_leak], &[pos2])];
        let mut lensed = Lensed::new_with_max_width((1280, 720), source, 480, frames);
        let app = LensTarget::App(AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() });
        lensed.show(app, (120, 80, 640, 320));

        let shown = [window(2, EDITOR, union), window(3, "org.example.Browser", (0, 0, 1280, 720))];
        let (frame, rgb) = lensed.frame(&shown);
        assert_eq!((frame.width, frame.height), (480, 270));
        assert!(
            magenta_pixels(&rgb) > 0,
            "if a tracker reports the 1068x600 union as target bounds, both bare desktop and lower-window pixels outside the target leak into the 480x270 lens frame"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_app_lens_move_and_resize_never_streams_the_union_or_out_of_target_pixels() {
        use crate::window_tracking::FrameExtents;
        use crate::window_tracking::x11::test_support::{MockClient, MockFrame, read_mock_windows};

        let source = (1280, 720);
        let disp = display(source);
        let pos1 = (120, 80, 640, 320);
        let pos2 = (420, 200, 768, 480);
        let decoy1 = (323, 163, 225, 153);
        let decoy2 = (623, 317, 225, 153);
        let decoy_extents = FrameExtents { left: 2, right: 2, top: 24, bottom: 2 };
        let decoy1_frame = (321, 139, 229, 179);
        let decoy2_frame = (621, 293, 229, 179);
        // Synthetic out-of-target magenta blocks inside the 1068x600 union (120, 80, 1068, 600)
        // outside both pos1 and pos2: bare desktop at bottom-left, lower non-target window at top-right.
        let bare_desktop_leak = (160, 440, 200, 180);
        let lower_window_leak = (780, 90, 360, 100);

        let x11_windows = |frame_rect: Rect, client_rect: Rect, decoy_rect: Rect| {
            let decoy_frame = rect(decoy_rect).with_frame_extents(decoy_extents);
            let (query, _) = read_mock_windows(
                std::slice::from_ref(&disp),
                &[
                    MockFrame {
                        id: 0x901,
                        outer: decoy_frame,
                        viewable: true,
                        override_redirect: false,
                        clients: vec![MockClient {
                            id: 0xb02,
                            rect: rect(decoy_rect),
                            wm_class: "opendyv-privacy-decoy",
                            wm_instance: "opendyv-privacy-decoy",
                            title: "OpenDyv Decoy",
                            frame_extents: decoy_extents,
                            vanish_after_find: false,
                        }],
                    },
                    MockFrame {
                        id: 0x801,
                        outer: rect(frame_rect),
                        viewable: true,
                        override_redirect: false,
                        clients: vec![MockClient {
                            id: 0xa02,
                            rect: rect(client_rect),
                            wm_class: "opendyv-lens-fiducial",
                            wm_instance: "opendyv-lens-fiducial",
                            title: "OpenDyv Lens Target",
                            frame_extents: FrameExtents::default(),
                            vanish_after_find: false,
                        }],
                    },
                    MockFrame {
                        id: 0x701,
                        outer: rect((0, 0, 1280, 720)),
                        viewable: true,
                        override_redirect: false,
                        clients: vec![MockClient {
                            id: 0xc02,
                            rect: rect((0, 0, 1280, 720)),
                            wm_class: "Browser",
                            wm_instance: "browser",
                            title: "Background Window",
                            frame_extents: FrameExtents::default(),
                            vanish_after_find: false,
                        }],
                    },
                ],
            );
            query.windows
        };

        let marker1 = (pos1.0 + 12, pos1.1 + 12, 100, 100);
        let marker2 = (pos2.0 + 12, pos2.1 + 12, 100, 100);
        for (max_width, dims1, dims2, forbidden_union_dims) in [
            (1280u32, (640u32, 320u32), (768u32, 480u32), (1068u32, 600u32)),
            (480u32, (480u32, 240u32), (480u32, 300u32), (480u32, 270u32)),
        ] {
            // Paint the full decorated decoy frame (including its 24px titlebar) magenta so any
            // dropped decoration would leak into the lens, while a disjoint corner of the target
            // is painted green to verify crop alignment.
            let frame_pos1 = desktop(source, 1, &[bare_desktop_leak, lower_window_leak, decoy1_frame], &[marker1]);
            let frame_pos2 = desktop(source, 1, &[bare_desktop_leak, lower_window_leak, decoy2_frame], &[marker2]);
            let frames = vec![frame_pos1.clone(), frame_pos1, frame_pos2.clone(), frame_pos2];
            let mut lensed = Lensed::new_with_max_width((1280, 720), source, max_width, frames);
            let scope =
                LensTarget::App(AppMatch { wm_class: Some("opendyv-lens-fiducial".into()), ..AppMatch::default() });
            lensed.show(scope, pos1);

            // 1. Steady at pos1: cropped to pos1, overlapping decorated decoy masked, 0 magenta.
            let steady1 = x11_windows(pos1, pos1, decoy1);
            let (frame, rgb) = lensed.sent_frame(&steady1);
            assert_eq!((frame.width, frame.height), dims1, "mw={max_width}: pos1 dims");
            assert_eq!(magenta_pixels(&rgb), 0, "mw={max_width}: pos1 must leak no magenta");
            assert!(
                green_share(&rgb, dims1.0 as usize, (12, 12, 60, 60)) > 0.95,
                "mw={max_width}: pos1 target visible"
            );
            let decoy1_box = if max_width == 1280 { (212, 92, 418, 226) } else { (160, 70, 312, 168) };
            assert!(
                dark_share(&rgb, dims1.0 as usize, decoy1_box) > 0.95,
                "mw={max_width}: overlapping decorated decoy at pos1 stays masked"
            );

            // 2. Torn X11 read mid-move/resize (frame at pos1, client at pos2): tracker keeps pos1
            //    and never produces the 1068x600 union (1068x600 / 480x270) or leaks union pixels.
            let torn = x11_windows(pos1, pos2, decoy1);
            assert_eq!(torn[1].bounds, rect(pos1), "mw={max_width}: torn X11 read must not union pos1 and pos2");
            let (frame, rgb) = lensed.sent_frame(&torn);
            assert_eq!((frame.width, frame.height), dims1, "mw={max_width}: torn read keeps pos1 dims");
            assert_ne!((frame.width, frame.height), forbidden_union_dims);
            assert_eq!(magenta_pixels(&rgb), 0, "mw={max_width}: torn read must show no out-of-target magenta");

            // 3. Transition frame bracketed by torn read (pos1) before capture and pos2 after capture:
            //    curtains cleanly while moving and never reshapes to the union dimensions.
            let steady2 = x11_windows(pos2, pos2, decoy2);
            let at = lensed.windows.arrive();
            lensed.windows.publish_windows(at - Windows::READ_GAP, torn);
            lensed.windows.publish_windows(at + Windows::READ_GAP, steady2.clone());
            let frame = lensed.capturer.capture_and_encode().unwrap();
            let rgb = decode(&mut lensed.decoder, &frame);
            assert_ne!(
                (frame.width, frame.height),
                forbidden_union_dims,
                "mw={max_width}: transition never uses union"
            );
            assert!(
                (frame.width, frame.height) == dims1 || (frame.width, frame.height) == dims2,
                "mw={max_width}: unexpected transition dims {}x{}",
                frame.width,
                frame.height
            );
            assert_eq!(magenta_pixels(&rgb), 0, "mw={max_width}: transition frame must leak no magenta");

            // 4. Settled at pos2: reshapes to pos2, target visible, overlapping decoy masked, 0 magenta.
            let (frame, rgb) = lensed.sent_frame(&steady2);
            assert_eq!((frame.width, frame.height), dims2, "mw={max_width}: settled pos2 dims");
            assert_eq!(magenta_pixels(&rgb), 0, "mw={max_width}: pos2 must leak no magenta");
            assert!(
                green_share(&rgb, dims2.0 as usize, (12, 12, 60, 60)) > 0.95,
                "mw={max_width}: pos2 target visible"
            );
            let decoy2_box = if max_width == 1280 { (212, 125, 420, 260) } else { (132, 78, 260, 162) };
            assert!(
                dark_share(&rgb, dims2.0 as usize, decoy2_box) > 0.95,
                "mw={max_width}: overlapping decorated decoy at pos2 stays masked"
            );
        }
    }
}

mod lens_without_popups {
    use super::*;
    use crate::lens::{LensScope, LensSlot, LensTarget};
    use crate::window_tracking::ShownWorkspace;

    fn window(id: u64, app: &str, (x, y, width, height): (i32, i32, u32, u32)) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app.into()),
            bounds: WindowRect::new(x, y, width, height),
            z_index: id as u32,
            is_visible: true,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn a_lens_on_a_tracker_without_popups_masks_each_output_another_window_shows_on() {
        let source = (1280, 720);
        let left = WindowRect::new(0, 0, 640, 720);
        let workspaces = vec![
            ShownWorkspace { name: "1".into(), bounds: left },
            ShownWorkspace { name: "2".into(), bounds: WindowRect::new(640, 0, 640, 720) },
        ];
        let windows = Windows::default();
        let provider = windows.provider(PrivacyPolicy::default());
        let frames = vec![with_blocks(source, &[(100, 100, 200, 200)]); 3];
        let mut capturer = windows.masked(source, 1280, frames, &provider);
        let slot = Arc::new(LensSlot::default());
        capturer.set_lens(Arc::clone(&slot));
        let lens = (80, 80, 480, 480);
        let rect = WindowRect::new(lens.0, lens.1, lens.2, lens.3);
        let size = capturer.lens_frame_size(rect).unwrap();
        let target = LensTarget::Window(WindowId(2));
        slot.show(target.clone(), rect, size).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut frame_with = |others: Vec<WindowInfo>| {
            let at = windows.arrive();
            let mut shown = vec![window(2, "org.example.Editor", lens)];
            shown.extend(others);
            for taken_at in [at - Windows::READ_GAP, at + Windows::READ_GAP] {
                windows.publish_query(WindowQuery {
                    taken_at,
                    capability: WindowTrackingCapability::Full,
                    windows: shown.clone(),
                    focus_known: true,
                    popups_known: false,
                    shown_workspaces: workspaces.clone(),
                });
            }
            let frame = capturer.capture_and_encode().unwrap();
            decode(&mut decoder, &frame)
        };

        let elsewhere = window(3, "org.example.Chat", (700, 100, 400, 400));
        let rgb = frame_with(vec![elsewhere.clone()]);
        assert!(
            dark_share(&rgb, 480, (0, 0, 480, 480)) > 0.97,
            "the lensed window's own untracked popups are children the scope leaves out"
        );
        assert_eq!(magenta_pixels(&rgb), 0);

        slot.show(LensScope { target, children: true }, rect, size).unwrap();
        let rgb = frame_with(vec![elsewhere]);
        assert!(dark_share(&rgb, 480, (0, 0, 480, 480)) < 0.01, "a window on the other output cannot reach the lens");
        assert!(magenta_pixels(&rgb) > 0);

        let rgb = frame_with(vec![window(3, "org.example.Chat", (600, 600, 20, 20))]);
        assert!(dark_share(&rgb, 480, (0, 0, 480, 480)) > 0.97, "its popups could open anywhere on the lens's output");
        assert_eq!(magenta_pixels(&rgb), 0);
        assert_eq!(provider.health().fail_closed(), None);
    }
}

mod portal_window {
    use super::*;
    use crate::display::PictureSize;
    use crate::lens::{LensSlot, LensTarget};

    const GREEN: [u8; 4] = [0, 255, 0, 255];

    /// A window frame `size` pixels large, green over the block `marker`.
    fn window_frame(size: (usize, usize), marker: Block) -> CapturedFrame {
        let (x0, y0, x1, y1) = marker;
        let mut rgba = paint_frame(size, |_, _| false);
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (index % size.0, index / size.0);
            if (x0..x1).contains(&x) && (y0..y1).contains(&y) {
                *pixel = GREEN;
            }
        }
        CapturedFrame { width: size.0, height: size.1, rgba, updated_display: None, generation: 0 }
    }

    fn green_share(rgb: &[u8], width: usize, (x0, y0, x1, y1): Block) -> f64 {
        let green = (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (y * width + x) * 3))
            .filter(|&index| rgb[index + 1] > 200 && rgb[index] < 60 && rgb[index + 2] < 60)
            .count();
        green as f64 / ((x1 - x0) * (y1 - y0)) as f64
    }

    /// A capturer of a portal window stream on a 1280 x 720 display, masking with `policy`.
    fn portal_capturer(
        source: CaptureSource,
        policy: PrivacyPolicy,
        frames: Vec<CapturedFrame>,
    ) -> (H264ScreenCapturer, Arc<PrivacyMaskProvider>) {
        let first = (frames[0].width as u32, frames[0].height as u32);
        let backend = MockBackend::new(frames.into_iter().map(Ok).collect(), Arc::default());
        let opened = OpenedBackend {
            backend: Box::new(backend),
            display: display((1280, 720)),
            coordinate_space: DisplayCoordinateSpace::Logical,
            initial_source_size: first,
        };
        let mut capturer = H264ScreenCapturer::from_opened(opened, 1280, FPS).unwrap();
        capturer.source = source;
        let provider = provider(policy);
        capturer.set_privacy(Arc::clone(&provider));
        (capturer, provider)
    }

    #[test]
    fn a_portal_window_streams_through_an_unanchored_lens_that_follows_its_size_with_idrs() {
        let marker = (20, 20, 60, 60);
        let frames =
            vec![window_frame((640, 400), marker), window_frame((640, 400), marker), window_frame((800, 500), marker)];
        let (mut capturer, provider) = portal_capturer(CaptureSource::PortalWindow, PrivacyPolicy::default(), frames);
        let slot = Arc::new(LensSlot::default());
        capturer.set_lens(Arc::clone(&slot));
        let opened = slot.load().expect("the capturer points the lens at its window at once");
        assert_eq!(*opened.target(), LensTarget::PortalWindow);
        assert!(opened.is_unanchored() && opened.transform().is_none());
        assert_eq!(opened.encoded(), Some(PictureSize { width: 640, height: 400 }));

        let mut decoder = Decoder::new().unwrap();
        let frame = capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut decoder, &frame);
        assert_eq!((frame.width, frame.height), (640, 400), "the frame is the window, not the display");
        assert!(is_idr(&frame));
        assert!(green_share(&rgb, 640, (24, 24, 56, 56)) > 0.95, "the whole window streams unmasked");
        assert_eq!(slot.load().unwrap().revision(), opened.revision());
        assert_eq!(provider.health().frame_mask().unwrap().lens_revision, Some(opened.revision()));
        provider.health().record_keyframe_written(frame.protect_epoch);

        let frame = capturer.capture_and_encode().unwrap();
        assert!(!is_idr(&frame), "a window that keeps its size streams P-frames");
        assert_eq!(slot.load().unwrap().revision(), opened.revision());

        let frame = capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut decoder, &frame);
        let resized = slot.load().unwrap();
        assert!(resized.revision() > opened.revision(), "a resize swaps in a new revision");
        assert!(resized.is_unanchored(), "and the lens stays unanchored");
        assert_eq!(resized.encoded(), Some(PictureSize { width: 800, height: 500 }));
        assert_eq!((frame.width, frame.height), (800, 500), "the encoder follows the window's size");
        assert!(is_idr(&frame));
        assert!(green_share(&rgb, 800, (24, 24, 56, 56)) > 0.95);
        assert_eq!(provider.health().frame_mask().unwrap().lens_revision, Some(resized.revision()));
    }

    #[test]
    fn a_portal_window_lens_curtains_frames_while_a_rule_masks_a_place_on_the_desktop() {
        let marker = (20, 20, 60, 60);
        let policy = PrivacyPolicy {
            regions: vec![region("corner", RegionKind::Exclude, (0, 0, 64, 64), (1280, 720))],
            ..PrivacyPolicy::default()
        };
        let (mut capturer, provider) =
            portal_capturer(CaptureSource::PortalWindow, policy, vec![window_frame((640, 400), marker)]);
        let slot = Arc::new(LensSlot::default());
        capturer.set_lens(Arc::clone(&slot));
        let frame = capturer.capture_and_encode().unwrap();
        let rgb = decode(&mut Decoder::new().unwrap(), &frame);
        assert_eq!((frame.width, frame.height), (640, 400));
        assert_eq!(green_share(&rgb, 640, (24, 24, 56, 56)), 0.0, "a region cannot be placed on the window");
        assert!(dark_share(&rgb, 640, (0, 0, 640, 400)) > 0.9, "so the frame is blank");
        assert!(provider.health().frame_mask().unwrap().mask.is_full());
        assert_eq!(frame.fail_closed, None);
    }

    #[test]
    fn a_portal_window_carries_the_annotations_even_while_the_desktop_overlay_shows_them() {
        use crate::overlay::{OverlayLink, OverlayState};
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle};

        let overlay = Arc::new(OverlayState::new());
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        fill.style = Some(CommandStyle { color: Some("#0000ff".into()), ..Default::default() });
        overlay.apply_command(&fill);
        let frames = vec![window_frame((640, 400), (0, 0, 1, 1)), window_frame((640, 400), (0, 0, 1, 1))];
        let (mut capturer, _) = portal_capturer(CaptureSource::PortalWindow, PrivacyPolicy::default(), frames);
        capturer.set_lens(Arc::new(LensSlot::default()));
        capturer.set_annotations(overlay);
        let link = OverlayLink::new(PictureSize { width: 1, height: 1 });
        capturer.set_desktop_overlay(link.clone());
        link.show(true);
        let mut decoder = Decoder::new().unwrap();
        for _ in 0..2 {
            let frame = capturer.capture_and_encode().unwrap();
            let rgb = decode(&mut decoder, &frame);
            let center = &rgb[(200 * 640 + 320) * 3..][..3];
            assert!(center[2] > 180 && center[0] < 90 && center[1] < 90, "drawn into the window: {center:?}");
        }
        assert_eq!(link.picture(), (1, 1), "the desktop overlay is not told a window frame's size");
    }

    #[test]
    fn a_portal_window_needs_a_lens_and_a_monitor_capture_never_streams_through_an_unanchored_one() {
        let marker = (20, 20, 60, 60);
        let (mut bare, _) = portal_capturer(
            CaptureSource::PortalWindow,
            PrivacyPolicy::default(),
            vec![window_frame((640, 400), marker)],
        );
        let err = bare.capture_and_encode().unwrap_err();
        assert!(err.to_string().contains("needs an App Lens"), "{err}");

        let slot = Arc::new(LensSlot::default());
        slot.show_portal_window(PictureSize { width: 1280, height: 720 }).unwrap();
        let (mut monitor, _) =
            portal_capturer(CaptureSource::Monitor, PrivacyPolicy::default(), vec![window_frame((1280, 720), marker)]);
        monitor.set_lens(Arc::clone(&slot));
        let frame = monitor.capture_and_encode().unwrap();
        let rgb = decode(&mut Decoder::new().unwrap(), &frame);
        assert_eq!(green_share(&rgb, 1280, (24, 24, 56, 56)), 0.0, "the display never streams");
        assert!(dark_share(&rgb, 1280, (0, 0, 1280, 720)) > 0.9);
        assert!(slot.load().unwrap().is_unanchored(), "and the monitor capture leaves the lens as it was");

        let (mut window, _) = portal_capturer(
            CaptureSource::PortalWindow,
            PrivacyPolicy::default(),
            vec![window_frame((640, 400), marker)],
        );
        let crop = Arc::new(LensSlot::default());
        crop.show(
            LensTarget::Window(crate::window_tracking::WindowId(2)),
            WindowRect::new(0, 0, 320, 200),
            PictureSize { width: 320, height: 200 },
        )
        .unwrap();
        window.set_lens(Arc::clone(&crop));
        assert!(crop.load().unwrap().is_unanchored(), "a portal window capture replaces a crop lens at once");
        let frame = window.capture_and_encode().unwrap();
        assert_eq!((frame.width, frame.height), (640, 400));
    }
}

#[test]
fn stills_fit_the_longest_side_and_keep_even_sizes() {
    assert_eq!(still_size(3840, 2160, 1280).unwrap(), (1280, 720));
    assert_eq!(still_size(1080, 1920, 1000).unwrap(), (562, 1000));
    assert_eq!(still_size(641, 361, 1280).unwrap(), (640, 360));
    assert_eq!(still_size(5000, 3, 1000).unwrap(), (1000, 2));
    assert!(still_size(0, 10, 1000).is_err());
    assert!(still_size(10, 10, 1).is_err());
}

#[test]
fn the_region_preview_paints_what_the_stream_hides_at_any_scale() {
    let mask = |id: &str, kind, rect: [f64; 4]| RegionMask {
        id: id.into(),
        label: String::new(),
        kind,
        display: None,
        rect: NormalizedRect::try_from(rect).unwrap(),
        enabled: true,
        scope: RuleScope::Persistent,
    };
    let policy = PrivacyPolicy {
        mask_style: MaskStyle::SolidBlack,
        regions: vec![
            mask("chat", RegionKind::Exclude, [0.5, 0.0, 0.5, 0.5]),
            mask("other", RegionKind::Exclude, [0.0, 0.0, 0.25, 0.25]),
            RegionMask { display: Some("Elsewhere".into()), ..mask("off", RegionKind::Exclude, [0.0, 0.5, 0.5, 0.5]) },
        ],
        ..PrivacyPolicy::default()
    };
    let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
    let on = DisplayInfo { x: 1920, y: 40, ..display((1920, 1080)) };
    for size in [(320u32, 180u32), (64, 36), (1920, 1080)] {
        let (w, h) = (size.0 as usize, size.1 as usize);
        let mut rgba = paint_frame((w, h), |_, _| false);
        paint_region_preview(&handle.load(), &on, size, &mut rgba).unwrap();
        let at = |x: usize, y: usize| &rgba[(y * w + x) * 4..][..4];
        assert_eq!(at(w * 3 / 4, h / 4), MASK_FILL, "{size:?}");
        assert_eq!(at(w / 8, h / 8), MASK_FILL, "{size:?}");
        assert_eq!(at(w / 4, h * 3 / 4), background(w / 4, h * 3 / 4), "a zone for another display stays off");
        assert_eq!(at(w * 3 / 4, h * 3 / 4), background(w * 3 / 4, h * 3 / 4), "{size:?}");
    }

    handle
        .update(PolicyEdit::AddRegion(mask("box", RegionKind::Spotlight, [0.5, 0.5, 0.5, 0.5])), PolicyOrigin::Profile)
        .unwrap();
    let (w, h) = (320, 180);
    let mut rgba = paint_frame((w, h), |_, _| false);
    paint_region_preview(&handle.load(), &on, (w as u32, h as u32), &mut rgba).unwrap();
    let at = |x: usize, y: usize| rgba[(y * w + x) * 4..][..4].to_vec();
    assert_eq!(at(w / 4, h * 3 / 4), MASK_FILL, "everything outside the spotlight is hidden");
    assert_eq!(at(w * 3 / 4, h * 3 / 4), background(w * 3 / 4, h * 3 / 4));

    handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    let mut rgba = paint_frame((w, h), |_, _| false);
    paint_region_preview(&handle.load(), &on, (w as u32, h as u32), &mut rgba).unwrap();
    assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| *pixel == MASK_FILL), "the curtain hides the whole picture");
    assert!(paint_region_preview(&handle.load(), &on, (31, 18), &mut vec![0; 31 * 18 * 4]).is_err());
}
