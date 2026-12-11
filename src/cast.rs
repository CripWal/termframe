//! Asciicast (asciinema v2) parsing and animated SVG assembly.
//!
//! A recording is replayed by the caller into a [`Terminal`](crate::term::Terminal);
//! each captured screen is rendered with the regular SVG renderer and the
//! resulting documents are combined here into a single CSS-animated SVG.

use std::{fmt::Write as _, io::BufRead, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use termwiz::surface::Surface;

/// Shortest time a frame is shown, in seconds.
pub const MIN_FRAME_SECS: f64 = 0.05;

/// How long the final frame is held, in seconds, before the animation loops.
pub const FINAL_FRAME_SECS: f64 = 1.0;

/// One output event from an asciicast recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// Time since the start of the recording, in seconds.
    pub time: f64,
    /// Bytes written to the terminal.
    pub data: Vec<u8>,
}

/// A parsed asciicast v2 recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    /// Terminal width in columns from the recording header.
    pub width: u16,
    /// Terminal height in rows from the recording header.
    pub height: u16,
    /// Output events in recording order.
    pub events: Vec<Event>,
}

/// Parses an asciicast v2 recording from a file.
pub fn parse_file(path: &Path) -> Result<Recording> {
    let file =
        std::fs::File::open(path).with_context(|| format!("error opening {}", path.display()))?;
    parse(std::io::BufReader::new(file))
        .with_context(|| format!("error reading {}", path.display()))
}

/// Parses an asciicast v2 recording.
///
/// Input (`"i"`), marker (`"m"`) and resize (`"r"`) events are ignored; only
/// output (`"o"`) events affect the rendered screen. The asciicast v3 format,
/// which stores the header differently, is not supported.
pub fn parse(reader: impl BufRead) -> Result<Recording> {
    let mut lines = reader.lines();

    let header_line = lines.next().context("empty cast file")??;
    let header: Value = serde_json::from_str(&header_line).context("invalid cast header")?;

    let version = header
        .get("version")
        .and_then(Value::as_u64)
        .context("cast header missing version")?;
    if version != 2 {
        bail!("unsupported asciicast version {version}; only v2 is supported");
    }

    let width = dimension(&header, "width")?;
    let height = dimension(&header, "height")?;

    let mut events = Vec::new();
    for (index, line) in lines.enumerate() {
        let line = line.with_context(|| format!("error reading cast event #{}", index + 2))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .with_context(|| format!("invalid cast event on line {}", index + 2))?;
        let fields = value
            .as_array()
            .with_context(|| format!("cast event on line {} is not an array", index + 2))?;
        let time = fields
            .first()
            .and_then(Value::as_f64)
            .with_context(|| format!("cast event on line {} has no time", index + 2))?;
        if !time.is_finite() || time < 0.0 {
            bail!(
                "cast event on line {} has an invalid time: {time}",
                index + 2
            );
        }
        if fields.get(1).and_then(Value::as_str) == Some("o") {
            let data = fields.get(2).and_then(Value::as_str).unwrap_or_default();
            events.push(Event {
                time,
                data: data.as_bytes().to_vec(),
            });
        }
    }

    Ok(Recording {
        width,
        height,
        events,
    })
}

fn dimension(header: &Value, name: &str) -> Result<u16> {
    let value = header
        .get(name)
        .and_then(Value::as_u64)
        .with_context(|| format!("cast header missing {name}"))?;
    let value = u16::try_from(value)
        .with_context(|| format!("cast header {name} is out of range: {value}"))?;
    if value == 0 {
        bail!("cast header {name} must be greater than zero");
    }
    Ok(value)
}

/// Returns the file name to use as the default window title.
pub fn default_title(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}

/// Frames captured from a recording.
pub struct Capture {
    /// Timestamp of each frame, in seconds.
    pub times: Vec<f64>,
    /// Screen contents at each frame.
    pub screens: Vec<Surface>,
}

/// Replays a recording into `terminal` and captures one screen per stable pause.
///
/// A screen is stable when the recording pauses for at least `interval`, so
/// progressive output coalesces into one frame. Screens that do not change the
/// rendered output are skipped, and the final screen is always captured.
/// `skip` leading frames are dropped, but at least one frame is kept.
pub fn capture(
    terminal: &mut crate::term::Terminal,
    recording: &Recording,
    interval: Duration,
    skip: usize,
) -> Result<Capture> {
    let interval_secs = interval.as_secs_f64().max(0.001);
    let mut times = Vec::new();
    let mut screens = Vec::new();
    let mut last_fingerprint: Option<String> = None;

    for (index, event) in recording.events.iter().enumerate() {
        terminal.feed(std::io::Cursor::new(&event.data[..]), std::io::sink())?;
        let next = recording
            .events
            .get(index + 1)
            .map(|event| event.time)
            .unwrap_or(event.time + interval_secs);
        if next - event.time < interval_secs {
            continue;
        }
        let fingerprint = fingerprint(terminal.surface());
        if last_fingerprint.as_deref() != Some(fingerprint.as_str()) {
            times.push(event.time);
            screens.push(terminal.surface().clone());
            last_fingerprint = Some(fingerprint);
        }
    }

    // Always keep the final screen state.
    let final_fingerprint = fingerprint(terminal.surface());
    if last_fingerprint.as_deref() != Some(final_fingerprint.as_str()) {
        times.push(
            recording
                .events
                .last()
                .map(|event| event.time)
                .unwrap_or(0.0),
        );
        screens.push(terminal.surface().clone());
    }
    if screens.is_empty() {
        times.push(0.0);
        screens.push(terminal.surface().clone());
    }

    let skip = skip.min(screens.len().saturating_sub(1));
    if skip > 0 {
        screens.drain(..skip);
        times.drain(..skip);
    }

    Ok(Capture { times, screens })
}

/// Computes how long each captured frame stays on screen.
///
/// Frames are paced by their recorded timestamps. Pauses longer than
/// `max_idle` are shortened, and a frame is always shown for at least
/// [`MIN_FRAME_SECS`]. The final frame holds for [`FINAL_FRAME_SECS`].
pub fn frame_durations(times: &[f64], max_idle: Duration) -> Vec<f64> {
    let max_idle = max_idle.as_secs_f64().max(MIN_FRAME_SECS);
    times
        .iter()
        .enumerate()
        .map(|(index, time)| {
            let next = times
                .get(index + 1)
                .copied()
                .unwrap_or(time + FINAL_FRAME_SECS);
            (next - time).clamp(MIN_FRAME_SECS, max_idle)
        })
        .collect()
}

/// Combines rendered per-frame SVG documents into a single CSS-animated SVG.
///
/// Frames are stacked at the same origin. A `@keyframes` rule per frame shows
/// it only during its share of the timeline, paced by `durations`. The last
/// frame is shown as a static image when reduced motion is requested.
pub fn assemble(frames: &[String], durations: &[f64]) -> Result<String> {
    if frames.is_empty() {
        bail!("no frames to assemble");
    }
    if frames.len() != durations.len() {
        bail!(
            "frame count ({}) does not match duration count ({})",
            frames.len(),
            durations.len()
        );
    }
    if durations
        .iter()
        .any(|duration| !duration.is_finite() || *duration <= 0.0)
    {
        bail!("frame durations must be finite and greater than zero");
    }

    let (width, height) = extract_size(&frames[0])?;
    let total: f64 = durations.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        bail!("recording has no measurable duration");
    }

    let mut cumulative = 0.0;
    let mut bounds = Vec::with_capacity(frames.len());
    for duration in durations {
        cumulative += duration;
        bounds.push(cumulative / total * 100.0);
    }
    if let Some(last) = bounds.last_mut() {
        *last = 100.0;
    }

    let mut out = String::with_capacity(frames.iter().map(String::len).sum::<usize>() + 4096);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">"
    );
    out.push_str("<style>\n");
    out.push_str(".frame{opacity:0}\n");
    for (index, end) in bounds.iter().enumerate() {
        let start = if index == 0 { 0.0 } else { bounds[index - 1] };
        let start = number(start);
        let end = number(*end);
        let _ = writeln!(
            out,
            "@keyframes f{index} {{ {} }}",
            keyframes(index, frames.len(), &start, &end)
        );
    }
    out.push_str(
        "@media (prefers-reduced-motion: reduce){.frame{animation:none !important}.frame:last-of-type{opacity:1}}\n",
    );
    out.push_str("</style>\n");

    for (index, frame) in frames.iter().enumerate() {
        let _ = writeln!(
            out,
            "<g class=\"frame\" style=\"animation:f{index} {}s steps(1,end) infinite\">",
            number(total)
        );
        out.push_str(&namespace_ids(frame, index));
        out.push_str("\n</g>\n");
    }
    out.push_str("</svg>\n");
    Ok(out)
}

fn keyframes(index: usize, count: usize, start: &str, end: &str) -> String {
    match (index == 0, index + 1 == count) {
        (true, true) => "0%,100% { opacity: 1 }".to_owned(),
        (true, false) => format!("0%,{end}% {{ opacity: 1 }} {end}%,100% {{ opacity: 0 }}"),
        (false, true) => {
            format!("0%,{start}% {{ opacity: 0 }} {start}%,100% {{ opacity: 1 }}")
        }
        (false, false) => format!(
            "0%,{start}% {{ opacity: 0 }} {start}%,{end}% {{ opacity: 1 }} {end}%,100% {{ opacity: 0 }}"
        ),
    }
}

/// Formats a number compactly while keeping enough precision for keyframes.
fn number(value: f64) -> String {
    let mut value = format!("{value:.6}");
    while value.ends_with('0') {
        value.pop();
    }
    if value.ends_with('.') {
        value.pop();
    }
    value
}

/// Extracts the outer `width` and `height` attributes from a rendered frame.
fn extract_size(svg: &str) -> Result<(f64, f64)> {
    let tag_end = svg.find('>').context("invalid frame SVG")?;
    let tag = &svg[..tag_end];
    let width = capture_number(tag, "width").context("frame SVG missing width")?;
    let height = capture_number(tag, "height").context("frame SVG missing height")?;
    Ok((width, height))
}

fn capture_number(tag: &str, attribute: &str) -> Option<f64> {
    let needle = format!(" {attribute}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    tag[start..end].parse().ok()
}

/// Prefixes every element ID in a frame so IDs stay unique across frames.
///
/// The renderer emits IDs such as `shadow` and `header` for the window chrome.
/// Repeating them once per frame would make the combined document invalid and
/// make `url(#...)` references ambiguous.
fn namespace_ids(svg: &str, frame: usize) -> String {
    let mut ids = Vec::new();
    let mut rest = svg;
    while let Some(start) = rest.find("id=\"") {
        let after = &rest[start + "id=\"".len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let id = &after[..end];
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
        rest = &after[end + 1..];
    }

    let mut out = svg.to_owned();
    for id in ids {
        let new = format!("f{frame}-{id}");
        out = out.replace(&format!("id=\"{id}\""), &format!("id=\"{new}\""));
        out = out.replace(&format!("url(#{id})"), &format!("url(#{new})"));
        out = out.replace(&format!("href=\"#{id}\""), &format!("href=\"#{new}\""));
    }
    out
}

/// Returns a fingerprint of the rendered screen contents.
///
/// The fingerprint covers the text and all cell attributes, including
/// foreground, background and reverse video, so frames that only change
/// styling or highlighting are not treated as duplicates.
pub fn fingerprint(surface: &Surface) -> String {
    let mut fingerprint = String::new();
    let (width, _) = surface.dimensions();
    for line in surface.screen_lines() {
        for x in 0..width {
            if let Some(cell) = line.get_cell(x) {
                let _ = write!(fingerprint, "{}|{:?}|", cell.str(), cell.attrs());
            }
        }
    }
    fingerprint
}

#[cfg(test)]
mod tests;
