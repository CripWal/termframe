use super::*;
use std::io::Cursor;
use std::time::Duration;

fn frame(width: f64, height: f64, body: &str) -> String {
    format!("<svg width=\"{width}\" height=\"{height}\">{body}</svg>")
}

#[test]
fn parse_reads_header_and_output_events() {
    let input = concat!(
        "{\"version\":2,\"width\":80,\"height\":24}\n",
        "[0.5,\"o\",\"hello\"]\n",
        "[0.6,\"i\",\"ignored\"]\n",
        "[0.7,\"m\",\"marker\"]\n",
        "[0.8,\"r\",\"120x40\"]\n",
        "[1.0,\"o\",\"world\"]\n",
    );
    let recording = parse(Cursor::new(input)).unwrap();
    assert_eq!(recording.width, 80);
    assert_eq!(recording.height, 24);
    assert_eq!(
        recording.events,
        vec![
            Event {
                time: 0.5,
                data: b"hello".to_vec(),
            },
            Event {
                time: 1.0,
                data: b"world".to_vec(),
            },
        ]
    );
}

#[test]
fn parse_skips_blank_lines() {
    let input = "{\"version\":2,\"width\":10,\"height\":5}\n\n[1,\"o\",\"x\"]\n\n";
    let recording = parse(Cursor::new(input)).unwrap();
    assert_eq!(recording.events.len(), 1);
}

#[test]
fn parse_rejects_empty_input() {
    let error = parse(Cursor::new("")).unwrap_err();
    assert!(error.to_string().contains("empty cast file"));
}

#[test]
fn parse_rejects_missing_version() {
    let error = parse(Cursor::new("{\"width\":80,\"height\":24}\n")).unwrap_err();
    assert!(error.to_string().contains("missing version"));
}

#[test]
fn parse_rejects_unsupported_version() {
    let error = parse(Cursor::new("{\"version\":3,\"width\":80,\"height\":24}\n")).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported asciicast version 3")
    );
}

#[test]
fn parse_rejects_missing_dimensions() {
    let missing_width = parse(Cursor::new("{\"version\":2,\"height\":24}\n")).unwrap_err();
    assert!(missing_width.to_string().contains("missing width"));

    let missing_height = parse(Cursor::new("{\"version\":2,\"width\":80}\n")).unwrap_err();
    assert!(missing_height.to_string().contains("missing height"));
}

#[test]
fn parse_rejects_zero_dimensions() {
    let error = parse(Cursor::new("{\"version\":2,\"width\":0,\"height\":24}\n")).unwrap_err();
    assert!(error.to_string().contains("greater than zero"));
}

#[test]
fn parse_rejects_oversized_dimensions() {
    let error = parse(Cursor::new(
        "{\"version\":2,\"width\":70000,\"height\":24}\n",
    ))
    .unwrap_err();
    assert!(error.to_string().contains("out of range"));
}

#[test]
fn parse_rejects_malformed_event() {
    let input = "{\"version\":2,\"width\":10,\"height\":5}\nnot json\n";
    let error = parse(Cursor::new(input)).unwrap_err();
    assert!(error.to_string().contains("line 2"));
}

#[test]
fn parse_rejects_event_without_time() {
    let input = "{\"version\":2,\"width\":10,\"height\":5}\n[\"o\",\"x\"]\n";
    let error = parse(Cursor::new(input)).unwrap_err();
    assert!(error.to_string().contains("no time"));
}

#[test]
fn parse_rejects_negative_time() {
    let input = "{\"version\":2,\"width\":10,\"height\":5}\n[-1,\"o\",\"x\"]\n";
    let error = parse(Cursor::new(input)).unwrap_err();
    assert!(error.to_string().contains("invalid time"));
}

#[test]
fn parse_accepts_event_without_data() {
    let input = "{\"version\":2,\"width\":10,\"height\":5}\n[1,\"o\"]\n";
    let recording = parse(Cursor::new(input)).unwrap();
    assert_eq!(recording.events[0].data, Vec::<u8>::new());
}

#[test]
fn default_title_uses_file_name() {
    assert_eq!(
        default_title(Path::new("/tmp/demo.cast")),
        Some("demo.cast".to_owned())
    );
    assert_eq!(default_title(Path::new("/")), None);
}

#[test]
fn frame_durations_follow_recorded_timing() {
    let durations = frame_durations(&[0.0, 0.5, 2.0], Duration::from_millis(1000));
    assert_eq!(durations, vec![0.5, 1.0, 1.0]);
}

#[test]
fn frame_durations_clamp_long_idle_gaps() {
    let durations = frame_durations(&[0.0, 10.0], Duration::from_millis(1000));
    assert_eq!(durations, vec![1.0, 1.0]);
}

#[test]
fn frame_durations_enforce_minimum() {
    let durations = frame_durations(&[0.0, 0.001, 0.002], Duration::from_millis(1000));
    assert_eq!(durations, vec![0.05, 0.05, 1.0]);
}

#[test]
fn frame_durations_do_not_panic_below_minimum_idle() {
    for idle in [1, 10, 49, 50] {
        let durations = frame_durations(&[0.0, 0.01, 0.02], Duration::from_millis(idle));
        assert_eq!(durations.len(), 3);
        assert!(durations.iter().all(|d| *d >= MIN_FRAME_SECS));
    }
}

#[test]
fn frame_durations_single_frame_holds_final_frame_time() {
    assert_eq!(
        frame_durations(&[4.0], Duration::from_millis(250)),
        vec![0.25],
        "the final hold is clamped by --max-idle"
    );
    assert_eq!(
        frame_durations(&[4.0], Duration::from_millis(2500)),
        vec![1.0]
    );
}

#[test]
fn assemble_single_frame_is_static() {
    let svg = assemble(&[frame(20.0, 10.0, "x")], &[1.0]).unwrap();
    assert!(svg.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(svg.contains("viewBox=\"0 0 20 10\""));
    assert!(svg.contains("@keyframes f0 { 0%,100% { opacity: 1 } }"));
    assert!(svg.contains("animation:f0 1s steps(1,end) infinite"));
    assert!(!svg.contains("@keyframes f1"));
}

#[test]
fn assemble_orders_frames_by_share_of_timeline() {
    let frames = vec![
        frame(10.0, 5.0, "a"),
        frame(10.0, 5.0, "b"),
        frame(10.0, 5.0, "c"),
    ];
    let svg = assemble(&frames, &[1.0, 1.0, 2.0]).unwrap();
    assert!(svg.contains("@keyframes f0 { 0%,25% { opacity: 1 } 25%,100% { opacity: 0 } }"));
    assert!(svg.contains(
        "@keyframes f1 { 0%,25% { opacity: 0 } 25%,50% { opacity: 1 } 50%,100% { opacity: 0 } }"
    ));
    assert!(svg.contains("@keyframes f2 { 0%,50% { opacity: 0 } 50%,100% { opacity: 1 } }"));
    assert!(svg.contains("animation:f0 4s"));
    let first = svg.find(">a<").unwrap();
    let second = svg.find(">b<").unwrap();
    let third = svg.find(">c<").unwrap();
    assert!(first < second && second < third);
}

#[test]
fn assemble_rejects_empty_input() {
    let error = assemble(&[], &[]).unwrap_err();
    assert!(error.to_string().contains("no frames"));
}

#[test]
fn assemble_rejects_mismatched_lengths() {
    let error = assemble(&[frame(1.0, 1.0, "")], &[1.0, 2.0]).unwrap_err();
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn assemble_rejects_invalid_durations() {
    for duration in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let error = assemble(&[frame(1.0, 1.0, "")], &[duration]).unwrap_err();
        assert!(error.to_string().contains("durations must be finite"));
    }
}

#[test]
fn assemble_rejects_frame_without_size() {
    let error = assemble(&["<svg></svg>".to_owned()], &[1.0]).unwrap_err();
    assert!(error.to_string().contains("missing width"));
}

#[test]
fn assemble_rejects_frame_with_invalid_size() {
    let error = assemble(
        &["<svg width=\"wide\" height=\"5\"></svg>".to_owned()],
        &[1.0],
    )
    .unwrap_err();
    assert!(error.to_string().contains("missing width"));
}

#[test]
fn assemble_namespaces_ids_per_frame() {
    let content = "<defs><filter id=\"shadow\"></filter><clipPath id=\"header\"></clipPath></defs>\
        <rect filter=\"url(#shadow)\"/><rect clip-path=\"url(#header)\"/>";
    let frames = vec![frame(10.0, 5.0, content), frame(10.0, 5.0, content)];
    let svg = assemble(&frames, &[1.0, 1.0]).unwrap();

    assert!(svg.contains("id=\"f0-shadow\""));
    assert!(svg.contains("id=\"f1-shadow\""));
    assert!(svg.contains("id=\"f0-header\""));
    assert!(svg.contains("id=\"f1-header\""));
    assert!(svg.contains("url(#f0-shadow)"));
    assert!(svg.contains("url(#f1-shadow)"));
    assert!(!svg.contains("id=\"shadow\""));
    assert!(!svg.contains("url(#shadow)"));
}

#[test]
fn assemble_ids_are_unique_across_frames() {
    let content = "<defs><filter id=\"shadow\"></filter></defs><rect filter=\"url(#shadow)\"/>";
    let frames = vec![
        frame(10.0, 5.0, content),
        frame(10.0, 5.0, content),
        frame(10.0, 5.0, content),
    ];
    let svg = assemble(&frames, &[1.0, 1.0, 1.0]).unwrap();

    let mut ids: Vec<&str> = svg
        .match_indices("id=\"")
        .map(|(index, _)| {
            let rest = &svg[index + 4..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect();
    let count = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), count, "ids must be unique: {ids:?}");
}

#[test]
fn assemble_declares_reduced_motion_fallback() {
    let svg = assemble(&[frame(10.0, 5.0, ""), frame(10.0, 5.0, "")], &[1.0, 1.0]).unwrap();
    assert!(svg.contains("@media (prefers-reduced-motion: reduce)"));
    assert!(svg.contains(".frame:last-of-type{opacity:1}"));
}

#[test]
fn assemble_handles_large_durations() {
    let svg = assemble(&[frame(10.0, 5.0, "")], &[3600.0]).unwrap();
    assert!(svg.contains("animation:f0 3600s"));
}

#[test]
fn fingerprint_changes_with_foreground() {
    use termwiz::{cell::AttributeChange, color::ColorAttribute, surface::Change};

    let plain = Surface::new(2, 1);
    let mut colored = Surface::new(2, 1);
    colored.add_change(Change::Attribute(AttributeChange::Foreground(
        ColorAttribute::PaletteIndex(1),
    )));
    colored.add_change("ab");
    assert_eq!(fingerprint(&plain), fingerprint(&Surface::new(2, 1)));
    assert_ne!(fingerprint(&plain), fingerprint(&colored));
}

#[test]
fn fingerprint_changes_with_background() {
    use termwiz::{cell::AttributeChange, color::ColorAttribute, surface::Change};

    let plain = Surface::new(2, 1);
    let mut colored = Surface::new(2, 1);
    colored.add_change(Change::Attribute(AttributeChange::Background(
        ColorAttribute::PaletteIndex(4),
    )));
    colored.add_change("ab");
    assert_ne!(fingerprint(&plain), fingerprint(&colored));
}

#[test]
fn fingerprint_changes_with_reverse_video() {
    use termwiz::{cell::AttributeChange, surface::Change};

    let plain = Surface::new(2, 1);
    let mut reversed = Surface::new(2, 1);
    reversed.add_change(Change::Attribute(AttributeChange::Reverse(true)));
    reversed.add_change("ab");
    assert_ne!(fingerprint(&plain), fingerprint(&reversed));
}

#[test]
fn fingerprint_changes_with_text() {
    let mut left = Surface::new(4, 1);
    left.add_change("ab");
    let mut right = Surface::new(4, 1);
    right.add_change("cd");
    assert_ne!(fingerprint(&left), fingerprint(&right));
}

fn terminal(cols: u16, rows: u16) -> crate::term::Terminal {
    crate::term::Terminal::new(crate::term::Options {
        cols: Some(cols),
        rows: Some(rows),
        background: None,
        foreground: None,
        env: std::collections::HashMap::new(),
    })
}

fn recording(events: &[(f64, &str)]) -> Recording {
    Recording {
        width: 20,
        height: 5,
        events: events
            .iter()
            .map(|(time, data)| Event {
                time: *time,
                data: data.as_bytes().to_vec(),
            })
            .collect(),
    }
}

#[test]
fn capture_keeps_screens_after_stable_pauses() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[(0.0, "one\r\n"), (0.2, "two\r\n"), (1.0, "three")]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 0).unwrap();
    assert_eq!(capture.times, vec![0.0, 0.2, 1.0]);
    assert_eq!(capture.screens.len(), 3);
}

#[test]
fn capture_coalesces_dense_output() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[(0.0, "a"), (0.01, "b"), (0.02, "c")]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 0).unwrap();
    assert_eq!(capture.times, vec![0.02]);
    assert_eq!(capture.screens.len(), 1);
    assert!(capture.screens[0].screen_chars_to_string().contains("abc"));
}

#[test]
fn capture_skips_unchanged_screens() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[(0.0, "same"), (0.2, ""), (0.4, "")]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 0).unwrap();
    assert_eq!(capture.screens.len(), 1);
    assert_eq!(capture.times, vec![0.0]);
}

#[test]
fn capture_keeps_style_only_changes() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[
        (0.0, "hi"),
        (0.2, "\x1b[1;1H\x1b[7mhi"),
        (0.4, "\x1b[1;1H\x1b[44mhi"),
    ]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 0).unwrap();
    assert_eq!(
        capture.screens.len(),
        3,
        "reverse and background changes must be captured"
    );
}

#[test]
fn capture_skips_leading_frames() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[(0.0, "a"), (0.2, "b"), (0.4, "c")]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 1).unwrap();
    assert_eq!(capture.times, vec![0.2, 0.4]);
}

#[test]
fn capture_keeps_one_frame_when_skipping_all() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[(0.0, "a"), (0.2, "b")]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 99).unwrap();
    assert_eq!(capture.screens.len(), 1);
    assert_eq!(capture.times, vec![0.2]);
}

#[test]
fn capture_empty_recording_keeps_blank_frame() {
    let mut terminal = terminal(20, 5);
    let recording = recording(&[]);
    let capture = capture(&mut terminal, &recording, Duration::from_millis(80), 0).unwrap();
    assert_eq!(capture.screens.len(), 1);
    assert_eq!(capture.times, vec![0.0]);
}
