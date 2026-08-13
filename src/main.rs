// std imports
use std::{
    borrow::Cow,
    collections::HashMap,
    io::{self, IsTerminal, stdout},
    path::Path,
    process,
    rc::Rc,
};

// third-party imports
use anyhow::Context;
use base64::prelude::*;
use bitvec::prelude::*;
use clap::{CommandFactory, Parser};
use csscolorparser::Color;
use enumset_ext::EnumSetExt;
use env_logger::{self as logger};
use itertools::Itertools;
use portable_pty::CommandBuilder;
use rayon::prelude::*;

// local imports
use config::{
    Load, Patch, Settings, app_dirs, load::ItemInfo, mode::Mode, theme::ThemeConfig,
    winstyle::{Window, WindowStyleConfig},
};
use error::{AppInfoProvider, Result, UsageRequest, UsageResponse};
use font::FontFile;
use fontformat::FontFormat;
use render::{CharSet, CharSetFn, svg::SvgRenderer};
use term::Terminal;
use termframe::syntax;
use termwiz::{color::SrgbaTuple, surface::Surface};
use theme::{AdaptiveTheme, Theme};

// private modules
mod appdirs;
mod cast;
mod cli;
mod command;
mod config;
mod error;
mod font;
mod fontformat;
mod help;
mod render;
mod term;
mod theme;
mod ureqmw;
mod xerr;

/// Entry point of the application
fn main() {
    let app = App::new();

    if let Err(err) = app.run() {
        err.log(&AppInfo);
        process::exit(1);
    }
}

/// Provides application-specific information
struct AppInfo;

impl AppInfoProvider for AppInfo {
    /// Suggests usage information based on the request
    fn usage_suggestion(&self, request: UsageRequest) -> Option<UsageResponse> {
        match request {
            UsageRequest::ListThemes => Some(("--list-themes".into(), "".into())),
            UsageRequest::ListWindowStyles => Some(("--list-window-styles".into(), "".into())),
        }
    }
}

/// Represents the application
struct App {
    ua: Option<ureq::Agent>,
}

impl App {
    /// Creates a new instance of the application
    fn new() -> Self {
        let mut ua = None;
        if let Some(dirs) = app_dirs() {
            ua = Some(
                ureq::Agent::config_builder()
                    .middleware(ureqmw::cache::new(&dirs.cache_dir))
                    .tls_config(tls_config())
                    .build()
                    .into(),
            );
        }

        Self { ua }
    }

    /// Runs the application
    fn run(&self) -> Result<()> {
        let settings = bootstrap()?;

        let opt = cli::Opt::parse_from(wild::args());

        if let Some(verbosity) = opt.help {
            let command = || cli::Opt::command();
            match verbosity {
                cli::HelpVerbosity::Short => command().print_help()?,
                cli::HelpVerbosity::Long => command().print_long_help()?,
            };
            return Ok(());
        }

        if let Some(shell) = opt.shell_completions {
            print_shell_completions(shell);
            return Ok(());
        }
        if opt.man_page {
            return print_man_page();
        }
        if let Some(tags) = opt.list_themes {
            return list_themes(tags);
        }
        if let Some(tags) = opt.list_syntax_themes {
            return list_syntax_themes(tags);
        }
        if opt.list_window_styles {
            return list_window_styles();
        }
        if opt.list_fonts {
            return list_fonts(&settings);
        }

        let settings = Rc::new(opt.patch(settings));

        let mode = settings.mode.into();

        let theme = settings.theme.resolve(mode);
        let theme = if theme == "-" {
            AdaptiveTheme::default().resolve(mode)
        } else {
            log::debug!("use theme {:?}", theme);
            let cfg = ThemeConfig::load_hybrid(theme)?;
            Rc::new(Theme::from_config(cfg.theme.resolve(mode)))
        };
        let window = WindowStyleConfig::load_hybrid(&settings.window.style)?.window;

        let mut terminal = Terminal::new(term::Options {
            cols: Some(
                settings
                    .terminal
                    .width
                    .initial_or(opt.width.min().or_else(|| opt.width.max()).unwrap_or(240)),
            ),
            rows: Some(
                settings.terminal.height.initial_or(
                    opt.height
                        .min()
                        .or_else(|| opt.height.max())
                        .unwrap_or(1024),
                ),
            ),
            background: Some(theme.bg.convert()),
            foreground: Some(theme.fg.convert()),
            env: settings.env.clone(),
        });

        let timeout = Some(std::time::Duration::from_secs(opt.timeout));

        if let Some(cast_path) = &opt.cast {
            return self.render_cast(cast_path, &settings, &opt, theme, window, mode);
        }

        if let Some(command) = &opt.command {
            if opt.show_command {
                let theme: Option<syntax::Theme> = settings
                    .syntax
                    .theme
                    .as_ref()
                    .map(|t| t.resolve(mode))
                    .and_then(|name| {
                        if !matches!(name, "-" | "") {
                            Some(name)
                        } else {
                            None
                        }
                    })
                    .map(|name| name.parse())
                    .transpose()
                    .map_err(|e: syntax::ThemeParseError| anyhow::anyhow!(e))?;
                if let Some(theme) = &theme {
                    log::debug!("use syntax theme {:?}", theme.display_name());
                }
                let command = command::to_terminal(&opt.command_prompt, command, &opt.args, theme);
                terminal.feed(io::Cursor::new(command), io::sink())?;
            }

            let mut command = CommandBuilder::new(command);
            command.args(&opt.args);
            terminal.run(command, timeout)?;
        } else {
            if io::stdin().is_terminal() {
                return Ok(cli::Opt::command().print_help()?);
            }

            terminal.feed(io::BufReader::new(io::stdin()), io::sink())?;
        }

        let mut resized = false;
        let width = if matches!(opt.width.current, cli::Dimension::Fixed(_)) {
            terminal.surface().dimensions().0 as u16
        } else {
            let width = terminal.recommended_width();
            log::info!("recommended terminal width: {width}");
            opt.width.fit(width)
        };
        if terminal.surface().dimensions().0 as u16 != width {
            terminal.set_width(width);
            resized = true;
        }
        let height = if matches!(opt.height.current, cli::Dimension::Fixed(_)) {
            terminal.surface().dimensions().1 as u16
        } else {
            let height = terminal.recommended_height();
            log::info!("recommended terminal height: {height}");
            opt.height.fit(height)
        };
        if terminal.surface().dimensions().1 as u16 != height {
            resized = true;
        }
        terminal.set_height(height);
        if resized {
            log::info!("resized terminal to {width}x{height}");
        }

        let content = terminal.surface().screen_chars_to_string();

        let options = render::Options {
            settings: settings.clone(),
            font: self.make_font_options(&settings, content.chars().filter(|c| *c != '\n'))?,
            theme,
            window,
            title: opt
                .title
                .or_else(|| command::to_title(opt.command, &opt.args)),
            mode,
            background: Some(terminal.background().convert()),
            foreground: Some(terminal.foreground().convert()),
        };

        let output = opt
            .output
            .as_deref()
            .and_then(|s| (!matches!(s, "-" | "")).then_some(s));

        let mut output: Box<dyn io::Write> = if let Some(output) = output {
            Box::new(std::fs::File::create(output)?)
        } else {
            Box::new(stdout())
        };

        let renderer = SvgRenderer::new(options);
        renderer.render(terminal.surface(), &mut output)?;

        Ok(())
    }

    /// Renders an animated SVG from an asciicast recording.
    ///
    /// The recording is replayed into a `Terminal` sized to the cast header;
    /// the surface is snapshotted at each screen change (bounded by the frame
    /// interval), every frame is rendered with the normal `SvgRenderer`, and
    /// the results are combined into a CSS-animated SVG paced by the recorded
    /// timestamps.
    fn render_cast(
        &self,
        cast_path: &str,
        settings: &Rc<Settings>,
        opt: &cli::Opt,
        theme: Rc<Theme>,
        window: Window,
        mode: Mode,
    ) -> Result<()> {
        use std::io::Write;

        let cast = cast::parse_cast(Path::new(cast_path))?;
        let interval = std::time::Duration::from_millis(opt.frame_interval.max(1));

        let mut terminal = Terminal::new(term::Options {
            cols: Some(cast.width),
            rows: Some(cast.height),
            background: Some(theme.bg.convert()),
            foreground: Some(theme.fg.convert()),
            env: settings.env.clone(),
        });

        // Replay the recording, snapshotting the surface once per stable
        // screen. A "stable" screen is reached when the recording pauses for
        // at least the frame interval, so rapid progressive-render chunks
        // coalesce into a single frame instead of dozens of blank/partial
        // ones. The fingerprint includes colors so highlight/cursor movement
        // (which only changes attributes, not characters) is captured too.
        let mut snapshots: Vec<(f64, Surface)> = Vec::new();
        let mut last_fp: Option<String> = None;
        for (i, event) in cast.events.iter().enumerate() {
            terminal.feed(io::Cursor::new(&event.data[..]), io::sink())?;
            let next_time = cast
                .events
                .get(i + 1)
                .map(|e| e.time)
                .unwrap_or(event.time + 1.0);
            if next_time - event.time >= interval.as_secs_f64() {
                let fp = surface_fingerprint(terminal.surface());
                if last_fp.as_deref() != Some(fp.as_str()) {
                    snapshots.push((event.time, terminal.surface().clone()));
                    last_fp = Some(fp);
                }
            }
        }
        // Always keep the final screen state.
        let final_fp = surface_fingerprint(terminal.surface());
        if last_fp.as_deref() != Some(final_fp.as_str()) {
            let t = cast.events.last().map(|e| e.time).unwrap_or(0.0);
            snapshots.push((t, terminal.surface().clone()));
        }
        if snapshots.is_empty() {
            snapshots.push((0.0, terminal.surface().clone()));
        }

        // Trim the leading boot frames. ComicMeta prints its wordmark logo
        // before the real UI renders, so the first snapshots are logo-only
        // and make the animation look broken when it starts. Drop leading
        // frames whose content is a small fraction of the largest frame's
        // content (the logo/partial states), so the animation opens on the
        // actual interface.
        // Trim the leading boot frames. ComicMeta prints its wordmark logo
        // before the real UI renders, so the first snapshots are logo-only
        // and make the animation look broken when it starts. Drop leading
        // frames that only fill a handful of lines (the logo), keeping the
        // animation opens on the actual interface.
        while snapshots.len() > 1 && non_empty_lines(&snapshots[0].1) < 8 {
            snapshots.remove(0);
        }

        // Frame durations paced by the recorded timing, with idle gaps clamped
        // so long pauses don't dominate; the final frame holds for a short
        // tail so it is readable before the loop restarts.
        let max_idle = std::time::Duration::from_millis(opt.max_idle.max(1)).as_secs_f64();
        let mut durations: Vec<f64> = Vec::with_capacity(snapshots.len());
        for (i, (t, _)) in snapshots.iter().enumerate() {
            let next = snapshots
                .get(i + 1)
                .map(|(nt, _)| *nt)
                .unwrap_or(t + 1.0);
            durations.push((next - t).clamp(0.05, max_idle));
        }

        // Font options must cover every character across all frames.
        let all_chars: String = snapshots
            .iter()
            .map(|(_, s)| s.screen_chars_to_string())
            .collect();
        let font = self.make_font_options(settings, all_chars.chars().filter(|c| *c != '\n'))?;

        let options = render::Options {
            settings: settings.clone(),
            font,
            theme: theme.clone(),
            window: window.clone(),
            title: opt
                .title
                .clone()
                .or_else(|| Some(format!("{cast_path} cast"))),
            mode,
            background: Some(terminal.background().convert()),
            foreground: Some(terminal.foreground().convert()),
        };

        let renderer = SvgRenderer::new(options);
        let mut frames = Vec::with_capacity(snapshots.len());
        for (_, surface) in &snapshots {
            let mut buffer = Vec::new();
            renderer.render(surface, &mut buffer)?;
            frames.push(String::from_utf8(buffer)?);
        }

        let animated = cast::assemble_animation(frames, durations)?;

        let output = opt
            .output
            .as_deref()
            .and_then(|s| (!matches!(s, "-" | "")).then_some(s));
        if let Some(output) = output {
            std::fs::write(output, animated)?;
        } else {
            stdout().write_all(animated.as_bytes())?;
        }
        Ok(())
    }

    /// Creates font options based on the settings and characters
    fn make_font_options<C>(&self, settings: &Settings, chars: C) -> Result<render::FontOptions>
    where
        C: IntoIterator<Item = char>,    {
        let mut width: Option<f32> = None;
        let mut ascender: f32 = 0.0;
        let mut descender: f32 = 0.0;

        let families = settings.font.family.resolve();

        let mut files = settings
            .fonts
            .par_iter()
            .filter(|font| families.contains(&font.family))
            .flat_map(|font| {
                font.files
                    .par_iter()
                    .rev()
                    .map(move |file| (&font.family, file))
            })
            .map(|(family, file)| {
                self.load_font(file)
                    .with_context(|| format!("failed to load font {file}"))
                    .map(|file| (family, file))
            })
            .collect::<Result<Vec<_>, _>>()?;

        files.sort_by_key(|(family, _)| {
            families
                .iter()
                .position(|f| f == *family)
                .map(|i| -(i as i64))
        });

        let mut fonts = Vec::new();

        for (family, file) in &files {
            let font = file.font().unwrap();
            let url = file.location().url().unwrap().to_string();
            fonts.push((url, family, font));
        }

        let mut used: HashMap<char, BitVec> = HashMap::new();

        for ch in chars {
            if used.contains_key(&ch) {
                continue;
            }

            let mut bitmap = BitVec::repeat(false, fonts.len());
            for (i, (_, _, font)) in fonts.iter_mut().enumerate() {
                if font.has_char(ch) {
                    bitmap.set(i, true);
                }
            }

            log::debug!("provided by fonts {bitmap:?}: char {ch:<2} {ch:?}");
            used.insert(ch, bitmap);
        }

        let mut faces = Vec::new();
        let used = Rc::new(used);

        for (i, (url, family, font)) in fonts.iter_mut().enumerate().rev() {
            let mut metrics_match = true;
            if let Some(width) = &mut width {
                metrics_match = *width == font.width();
            } else {
                width = Some(font.width());
                ascender = font.ascender();
                descender = font.descender();
            };

            let used = used.clone();
            let chars = Rc::new(CharSetFn::new(move |ch| {
                used.get(&ch)
                    .and_then(|bitmap| bitmap.get(i).as_deref().copied())
                    .unwrap_or(false)
            }));

            let face = make_font_face(family, url, font, chars, metrics_match);

            log::debug!(
                "font face #{i:02}: weight={weight:?} style={style:?} url={url:?}",
                weight = face.weight,
                style = face.style
            );

            faces.push(face);
        }

        faces.reverse();

        for (i, (_, family, font)) in fonts.iter_mut().enumerate() {
            log::debug!(
                "font face info #{i:02}: configured-family={cf:?} family={family:?} name={name:?}",
                family = font.family(),
                name = font.name(),
                cf = family,
            );
        }

        let metrics = if let Some(width) = width {
            render::FontMetrics {
                width,
                ascender,
                descender,
            }
        } else {
            DEFAULT_FONT_METRICS
        };

        log::debug!(
            "font metrics: width={width} ascender={ascender} descender={descender}",
            width = metrics.width,
            ascender = metrics.ascender,
            descender = metrics.descender
        );

        log::debug!(
            "prepare font faces: embed-fonts={e} subset-fonts={s}",
            e = settings.rendering.svg.embed_fonts,
            s = settings.rendering.svg.subset_fonts,
        );
        if settings.rendering.svg.embed_fonts {
            for (i, (_, file)) in files.iter().enumerate() {
                let data = if settings.rendering.svg.subset_fonts {
                    let chars = used
                        .iter()
                        .filter(|x| x.1.get(i).as_deref().copied().unwrap_or(false))
                        .map(|x| *x.0);
                    let data = fonts[i].2.subset(chars)?;
                    faces[i].format = Some(FontFormat::Ttf);
                    Cow::Owned(data)
                } else {
                    Cow::Borrowed(file.data())
                };
                log::debug!(
                    "prepare font face #{i:02} to be embedded: {len} bytes",
                    len = data.len()
                );
                faces[i].url = format!(
                    "data:{};base64,{}",
                    file.format().unwrap_or(FontFormat::Ttf).mime(),
                    BASE64_STANDARD.encode(data)
                );
            }
        }

        Ok(render::FontOptions {
            family: families,
            size: settings.font.size.into(),
            metrics,
            faces,
            weights: settings.font.weights.convert(),
        })
    }

    /// Loads a font file from a given path or URL
    fn load_font<S: AsRef<str>>(&self, file: S) -> Result<FontFile> {
        let file = file.as_ref();
        let location = font::Location::from(file);

        match location {
            font::Location::File(path) => Ok(FontFile::load_file(path)?),
            font::Location::Url(url) => {
                if let Some(ua) = &self.ua {
                    Ok(FontFile::load_url_with_agent(url, ua)?)
                } else {
                    Ok(FontFile::load_url(url)?)
                }
            }
        }
    }
}

/// A string fingerprint of a terminal surface that includes cell colors, so
/// screen changes that only move the highlight/cursor are detected.
fn surface_fingerprint(surface: &Surface) -> String {
    use std::fmt::Write;
    let mut fp = String::new();
    for line in surface.screen_lines() {
        for x in 0..surface.dimensions().0 {
            if let Some(cell) = line.get_cell(x) {
                let _ = write!(fp, "{:?}:{:?}|", cell.str(), cell.attrs().foreground());
            }
        }
    }
    fp
}

/// Number of screen lines that contain any non-whitespace content.
fn non_empty_lines(surface: &Surface) -> usize {
    surface
        .screen_chars_to_string()
        .lines()
        .filter(|line| line.chars().any(|c| !c.is_whitespace()))
        .count()
}

/// Prints the manual page
fn print_man_page() -> Result<()> {
    let man = clap_mangen::Man::new(cli::Opt::command());
    man.render(&mut stdout())?;
    Ok(())
}

/// Prints shell completions for the specified shell
fn print_shell_completions(shell: clap_complete::Shell) {
    let mut cmd = cli::Opt::command();
    let name = cmd.get_name().to_string();
    clap_complete::generate(shell, &mut cmd, name, &mut stdout());
}

/// Lists available window styles
fn list_window_styles() -> Result<()> {
    list_assets(WindowStyleConfig::list()?)
}

/// Lists available fonts
fn list_fonts(settings: &Settings) -> Result<()> {
    for font in &settings.fonts {
        println!("{}", font.family);
    }
    Ok(())
}

/// Lists available themes based on the provided tags
fn list_themes(tags: Option<cli::ThemeTagSet>) -> Result<()> {
    let items = ThemeConfig::list()?;
    let mut formatter = help::Formatter::new(stdout());

    formatter.format_grouped_list(
        items
            .into_iter()
            .filter(|(name, _)| {
                if let Some(tags) = tags {
                    ThemeConfig::load(name)
                        .ok()
                        .map(|theme| theme.tags.includes(*tags))
                        .unwrap_or(false)
                } else {
                    true
                }
            })
            .sorted_by_key(|x| (x.1.origin, x.0.clone()))
            .chunk_by(|x| x.1.origin)
            .into_iter()
            .map(|(origin, group)| (origin, group.map(|x| x.0))),
    )?;
    Ok(())
}

/// Lists available syntax highlighting themes optionally filtered by tags
fn list_syntax_themes(tags: Option<cli::ThemeTagSet>) -> Result<()> {
    let mut formatter = help::Formatter::new(stdout());

    formatter.format_grouped_list(
        syntax::available_themes()
            .filter(|t| syntax_theme_matches_tags(t.appearance, tags))
            .sorted_by_key(|t| (t.appearance.to_string(), t.name.clone()))
            .chunk_by(|t| t.appearance)
            .into_iter()
            .map(|(appearance, group)| (appearance, group.map(|t| t.name.clone()))),
    )?;
    Ok(())
}

/// Checks if a syntax theme appearance matches the requested tag set.
/// Returns true for all themes when no tags are specified.
fn syntax_theme_matches_tags(
    appearance: syntax::Appearance,
    tags: Option<cli::ThemeTagSet>,
) -> bool {
    let Some(tags) = tags else {
        return true;
    };

    use config::theme::Tag;
    use syntax::Appearance;

    match appearance {
        Appearance::Dark => tags.contains(Tag::Dark),
        Appearance::Light => tags.contains(Tag::Light),
    }
}

/// Lists assets based on the provided items
fn list_assets(items: impl IntoIterator<Item = (String, ItemInfo)>) -> Result<()> {
    let mut formatter = help::Formatter::new(stdout());

    formatter.format_grouped_list(
        items
            .into_iter()
            .sorted_by_key(|x| (x.1.origin, x.0.clone()))
            .chunk_by(|x| x.1.origin)
            .into_iter()
            .map(|(origin, group)| (origin, group.map(|x| x.0))),
    )?;
    Ok(())
}

/// Bootstraps the application settings
// On Windows, use native-tls to avoid ring/clang requirement
#[cfg(target_os = "windows")]
fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build()
}

#[cfg(not(target_os = "windows"))]
fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder().build()
}

fn bootstrap() -> Result<Settings> {
    if std::env::var(TERMFRAME_DEBUG_LOG).is_ok() {
        logger::Builder::from_env(TERMFRAME_DEBUG_LOG)
            .format_timestamp_micros()
            .init();
        log::debug!("logging initialized");
    } else {
        logger::Builder::new()
            .filter_level(log::LevelFilter::Warn)
            .format_timestamp_millis()
            .init()
    }

    let opt = cli::BootstrapOpt::parse().args;

    let (offset, no_default_configs) = opt
        .config
        .iter()
        .rposition(|x| x.is_empty() || x == "-")
        .map(|x| (x + 1, true))
        .unwrap_or_default();
    let configs = &opt.config[offset..];

    let settings = config::at(configs).no_default(no_default_configs).load()?;
    config::global::initialize(settings.clone());

    Ok(settings)
}

/// Creates a font face based on the provided parameters
fn make_font_face(
    family: &str,
    url: &mut String,
    font: &mut font::Font,
    chars: Rc<dyn CharSet>,
    metrics_match: bool,
) -> render::FontFace {
    if let Some(ff) = font.family()
        && ff != family
    {
        log::warn!("font family mismatch for {url}: expected {family:?}, got {ff:?}",);
    }

    render::FontFace {
        family: family.to_owned(),
        weight: if let Some((min, max)) = font.weight_axis() {
            render::FontWeight::Variable(f32::from(min) as u16, f32::from(max) as u16)
        } else if font.bold() {
            render::FontWeight::Bold
        } else if font.weight() == 400 {
            render::FontWeight::Normal
        } else {
            render::FontWeight::Fixed(font.weight())
        },
        style: if font.italic() {
            Some(render::FontStyle::Italic)
        } else if font.has_italic_axis() {
            None
        } else {
            Some(render::FontStyle::Normal)
        },
        format: font.format(),
        url: url.clone(),
        chars,
        metrics_match,
    }
}

const TERMFRAME_DEBUG_LOG: &str = "TERMFRAME_DEBUG_LOG";
const DEFAULT_FONT_METRICS: render::FontMetrics = render::FontMetrics {
    width: 0.6,
    ascender: 1.02,
    descender: -0.3,
};

/// Trait for converting between types
trait Convert<T> {
    fn convert(&self) -> T;
}

impl Convert<render::FontWeight> for config::FontWeight {
    fn convert(&self) -> render::FontWeight {
        match self {
            config::FontWeight::Normal => render::FontWeight::Normal,
            config::FontWeight::Bold => render::FontWeight::Bold,
            config::FontWeight::Fixed(weight) => render::FontWeight::Fixed(*weight),
        }
    }
}

impl Convert<render::FontWeights> for config::FontWeights {
    fn convert(&self) -> render::FontWeights {
        render::FontWeights {
            normal: self.normal.convert(),
            bold: self.bold.convert(),
            faint: self.faint.convert(),
        }
    }
}

impl Convert<SrgbaTuple> for Color {
    fn convert(&self) -> SrgbaTuple {
        let x = self.to_rgba8();
        (x[0], x[1], x[2], x[3]).into()
    }
}

impl Convert<Color> for SrgbaTuple {
    fn convert(&self) -> Color {
        self.as_rgba_u8().into()
    }
}
