use super::*;
use crate::privacy::{
    AppMatch, AppRule, MaskSource, MaskStyle, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyPolicy,
    PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, RuleMode, RuleScope, SourceFault, Unavailable,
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
    let frames = frames
        .into_iter()
        .map(|rgba| Ok(CapturedFrame { width: source.0, height: source.1, rgba, updated_display: None, generation: 0 }))
        .collect();
    H264ScreenCapturer::from_opened(
        OpenedBackend {
            backend: Box::new(MockBackend::new(frames, Arc::new(AtomicBool::new(false)))),
            display: display(source),
            coordinate_space: DisplayCoordinateSpace::Physical,
            initial_source_size: (source.0 as u32, source.1 as u32),
        },
        max_width as u32,
        FPS,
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

#[derive(Default)]
struct Windows(WindowSnapshotPublisher);

impl Windows {
    fn show(&self, blocks: &[Block]) -> u64 {
        self.publish(Instant::now(), blocks)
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
        let capability = WindowTrackingCapability::Full;
        let query = WindowQuery {
            taken_at,
            capability,
            windows,
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        };
        self.0.publish_query(query).serial()
    }

    fn fail(&self) {
        self.0.publish_failure(Instant::now(), "query failed");
    }

    fn provider(&self, policy: PrivacyPolicy) -> Arc<PrivacyMaskProvider> {
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        Arc::new(PrivacyMaskProvider::new(handle).with_windows(self.0.clone()))
    }
}

fn deny_vault() -> PrivacyPolicy {
    PrivacyPolicy {
        app_rules: vec![AppRule {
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
fn curtain_blacks_out_the_stream_and_lifts_without_an_idr() {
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
    assert!(!lifted.is_keyframe, "revealing needs no IDR");
    assert_eq!(lifted.protect_epoch, curtain.protect_epoch);
    assert!(magenta_pixels(&decode(&mut decoder, &lifted)) > 0);
    assert!(health.frame_mask().unwrap().mask.is_empty());
}

#[test]
fn failed_window_source_streams_black_idrs_until_it_recovers() {
    let source = (1280, 720);
    let blocks = blocks(source);
    let windows = Windows::default();
    windows.fail();
    let provider = windows.provider(deny_vault());
    let health = provider.health();
    let mut capturer = masked(source, 1280, vec![with_blocks(source, &blocks); 4], &provider);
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
    masked(source, 640, vec![with_blocks(source, &blocks)], &provider).capture_and_encode().unwrap();
    assert!(provider.health().fail_closed().is_some());

    windows.show(&blocks);
    let frame = masked(source, 640, vec![with_blocks(source, &blocks)], &provider).capture_and_encode().unwrap();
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
    windows.publish(Instant::now() - Duration::from_secs(2), &[]);
    let stale = windows.provider(deny_vault());
    let mut capturer = masked(source, 640, vec![with_blocks(source, &blocks)], &stale);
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
    let mut capturer = masked(source, 1280, vec![with_blocks(source, &blocks); 3], &provider);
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
    let mut capturer = masked(source, 1280, frames, &provider);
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
