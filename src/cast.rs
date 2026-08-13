//! Asciicast (asciinema / termsvg v2) parsing and animated-SVG assembly.
//!
//! The recording is replayed by the caller into a `Terminal`; each captured
//! frame is rendered with the normal `SvgRenderer` and the resulting per-frame
//! SVG documents are combined here into a single CSS-animated SVG.

use anyhow::{Context, Result};
use std::io::BufRead;
use std::path::Path;

/// One output event from an asciicast recording.
pub struct CastEvent {
    pub time: f64,
    pub data: Vec<u8>,
}

/// A parsed asciicast v2 recording.
pub struct Cast {
    pub width: u16,
    pub height: u16,
    pub events: Vec<CastEvent>,
}

/// Parse an asciicast v2 recording: a JSON header line followed by one JSON
/// array per event, `[time, "o", "data"]` for output and `[time, "i", "data"]`
/// for input. Only output events affect the screen.
pub fn parse_cast(path: &Path) -> Result<Cast> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("error opening {}", path.display()))?;
    let mut lines = std::io::BufReader::new(file).lines();

    let header_line = lines.next().context("empty cast file")??;
    let header: serde_json::Value = serde_json::from_str(&header_line)?;
    let width = header["width"]
        .as_u64()
        .context("cast header missing width")? as u16;
    let height = header["height"]
        .as_u64()
        .context("cast header missing height")? as u16;

    let mut events = Vec::new();
    for line in lines {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(trimmed)?;
        let time = value[0].as_f64().context("bad cast event time")?;
        if value[1].as_str() == Some("o") {
            let data = value[2].as_str().unwrap_or("");
            events.push(CastEvent {
                time,
                data: data.as_bytes().to_vec(),
            });
        }
    }

    Ok(Cast {
        width,
        height,
        events,
    })
}

/// Assemble rendered per-frame SVG documents into a single CSS-animated SVG.
///
/// Each frame is a complete SVG rendered by the normal renderer; frames are
/// stacked at the same origin and a `@keyframes` rule per frame shows it only
/// during its own share of the timeline, paced by the recorded timing.
pub fn assemble_animation(frames: Vec<String>, durations: Vec<f64>) -> Result<String> {
    let count = frames.len();
    if count == 0 {
        anyhow::bail!("no frames captured from cast");
    }

    let (width, height) = extract_size(&frames[0])?;
    let total: f64 = durations.iter().sum();
    if total <= 0.0 {
        anyhow::bail!("cast has no measurable duration");
    }

    let mut cumulative = 0.0f64;
    let mut boundaries: Vec<(f64, f64)> = Vec::with_capacity(count);
    for d in &durations {
        let start = cumulative / total * 100.0;
        cumulative += d;
        let end = cumulative / total * 100.0;
        boundaries.push((start, end));
    }
    // Guarantee the final frame reaches 100%.
    if let Some((_, last_end)) = boundaries.last_mut() {
        *last_end = 100.0;
    }

    let mut out = String::with_capacity(1024 * 64);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\n"
    ));
    out.push_str("<style>\n");
    for (i, (start, end)) in boundaries.iter().enumerate() {
        let eps = 0.001;
        if *start <= 0.0 {
            out.push_str(&format!(
                "@keyframes f{i} {{ 0%,{end}% {{ visibility: visible }} {end_plus},100% {{ visibility: hidden }} }}\n",
                end_plus = end + eps
            ));
        } else if *end >= 100.0 {
            out.push_str(&format!(
                "@keyframes f{i} {{ 0%,{start}% {{ visibility: hidden }} {start},100% {{ visibility: visible }} }}\n"
            ));
        } else {
            out.push_str(&format!(
                "@keyframes f{i} {{ 0%,{start}% {{ visibility: hidden }} {start_plus},{end}% {{ visibility: visible }} {end_plus},100% {{ visibility: hidden }} }}\n",
                start_plus = start + eps,
                end_plus = end + eps,
            ));
        }
    }
    out.push_str("</style>\n");

    for (i, frame) in frames.iter().enumerate() {
        out.push_str(&format!(
            "<g style=\"animation:f{i} {total}s steps(1,end) infinite\">\n"
        ));
        out.push_str(frame);
        out.push_str("\n</g>\n");
    }
    out.push_str("</svg>\n");
    Ok(out)
}

/// Extract the outer SVG width/height attributes from a rendered frame.
fn extract_size(svg: &str) -> Result<(f64, f64)> {
    let width = capture_number(svg, "width").context("frame SVG missing width")?;
    let height = capture_number(svg, "height").context("frame SVG missing height")?;
    Ok((width, height))
}

fn capture_number(svg: &str, attr: &str) -> Option<f64> {
    let needle = format!(r#"{attr}=""#);
    let pos = svg.find(&needle)? + needle.len();
    let rest = &svg[pos..];
    let end = rest.find('"')?;
    rest[..end].parse().ok()
}
