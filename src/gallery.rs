//! Interactive gallery mode: show one image at a time on the alternate screen and navigate
//! between them with the keyboard.

use crate::app::load_gif_frames;
use crate::config::Config;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute, queue};
use image::{DynamicImage, ImageFormat, ImageReader};
use std::fs;
use std::io::{stdout, BufReader, Error, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use viuer::ViuResult;

const HINT: &str = "←/→ navigate · q quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Next,
    Prev,
    First,
    Last,
    Quit,
    Redraw,
}

/// What is currently being shown.
enum Content {
    Still(DynamicImage),
    Animated(Vec<(Duration, DynamicImage)>),
    /// A gif printed straight from the file, letting iTerm animate it natively.
    NativeGif,
    Failed(String),
}

/// Puts the terminal into raw mode on the alternate screen and restores it when dropped, so the
/// user's shell is left intact on errors and panics too.
struct TerminalGuard;

impl TerminalGuard {
    fn new() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = TerminalGuard;
        execute!(stdout(), EnterAlternateScreen, cursor::Hide)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(stdout(), cursor::Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

pub fn run(conf: &Config) -> ViuResult {
    if conf.files.contains(&"-") {
        return Err(Error::other("Gallery mode cannot read from standard input.").into());
    }
    let files = collect_files(&conf.files, conf.recursive)?;
    if files.is_empty() {
        return Err(Error::other("No images found.").into());
    }

    // viuer's kitty detection queries the terminal through stdin. Run it (and the iTerm check)
    // now, so the results are cached before crossterm's event reader owns the input.
    let use_kitty =
        conf.viuer_config.use_kitty && viuer::get_kitty_support() != viuer::KittySupport::None;
    let use_iterm = conf.viuer_config.use_iterm && viuer::is_iterm_supported();

    let view = viuer::Config {
        absolute_offset: true,
        x: 0,
        y: 0,
        restore_cursor: false,
        ..conf.viuer_config.clone()
    };

    let _guard = TerminalGuard::new()?;
    let mut idx = 0;

    'image: loop {
        let content = load(&files[idx], &view, use_iterm, conf.static_gif);
        clear_screen(use_kitty)?;

        let mut frame = 0;
        let mut dirty = true;
        loop {
            if dirty {
                draw(&content, frame, &files[idx], &view)?;
                draw_status(idx, &files, &content)?;
                dirty = false;
            }

            let timeout = match &content {
                Content::Animated(frames) => Some(conf.frame_duration.unwrap_or(frames[frame].0)),
                _ => None,
            };

            match wait_for_action(timeout)? {
                // The current gif frame has been shown long enough
                None => {
                    if let Content::Animated(frames) = &content {
                        frame = (frame + 1) % frames.len();
                        dirty = true;
                    }
                }
                Some(Action::Quit) => break 'image,
                Some(Action::Redraw) => continue 'image,
                Some(action) => {
                    let new_idx = navigate(idx, files.len(), action);
                    if new_idx != idx {
                        idx = new_idx;
                        continue 'image;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Expand the passed arguments into a list of files. Explicitly passed files are always kept;
/// files found inside directories are kept only if their extension looks like an image.
fn collect_files(args: &[&str], recursive: bool) -> ViuResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    for arg in args {
        let path = Path::new(arg);
        if fs::metadata(path)?.is_dir() {
            collect_dir(path, recursive, &mut files)?;
        } else {
            files.push(path.to_path_buf());
        }
    }
    Ok(files)
}

fn collect_dir(dir: &Path, recursive: bool, files: &mut Vec<PathBuf>) -> ViuResult {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            if recursive {
                collect_dir(&path, recursive, files)?;
            }
        } else if ImageFormat::from_path(&path).is_ok() {
            files.push(path);
        }
    }
    Ok(())
}

fn load(path: &Path, view: &viuer::Config, use_iterm: bool, static_gif: bool) -> Content {
    match try_load(path, view, use_iterm, static_gif) {
        Ok(content) => content,
        Err(e) => Content::Failed(e.to_string()),
    }
}

fn try_load(
    path: &Path,
    view: &viuer::Config,
    use_iterm: bool,
    static_gif: bool,
) -> ViuResult<Content> {
    let mut file = fs::File::open(path)?;
    let mut magic = [0u8; 20];
    let _ = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if image::guess_format(&magic).ok() == Some(ImageFormat::Gif) {
        if use_iterm && !static_gif {
            return Ok(Content::NativeGif);
        }
        let mut frames = load_gif_frames(view, BufReader::new(file))?;
        if static_gif || frames.len() == 1 {
            if frames.is_empty() {
                return Err(Error::other("GIF has no frames").into());
            }
            return Ok(Content::Still(frames.swap_remove(0).1));
        }
        return Ok(Content::Animated(frames));
    }

    let img = ImageReader::new(BufReader::new(file))
        .with_guessed_format()?
        .decode()?;
    Ok(Content::Still(img))
}

fn clear_screen(use_kitty: bool) -> ViuResult {
    let mut out = stdout();
    if use_kitty {
        // Delete all kitty image placements, they are not always removed by clearing the screen
        write!(out, "\x1b_Ga=d\x1b\\")?;
    }
    execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
    Ok(())
}

fn draw(content: &Content, frame: usize, path: &Path, view: &viuer::Config) -> ViuResult {
    match content {
        Content::Still(img) => {
            viuer::print(img, view)?;
        }
        Content::Animated(frames) => {
            viuer::print(&frames[frame].1, view)?;
        }
        Content::NativeGif => {
            viuer::print_from_file(path, view)?;
        }
        Content::Failed(_) => {}
    }
    Ok(())
}

fn draw_status(idx: usize, files: &[PathBuf], content: &Content) -> ViuResult {
    let (cols, rows) = terminal::size()?;
    let name = files[idx].display();
    let text = match content {
        Content::Failed(e) => format!("[{}/{}] {}: {}", idx + 1, files.len(), name, e),
        _ => format!("[{}/{}] {}   {}", idx + 1, files.len(), name, HINT),
    };
    let text: String = text.chars().take(cols as usize).collect();

    let mut out = stdout();
    queue!(
        out,
        cursor::MoveTo(0, rows.saturating_sub(1)),
        Clear(ClearType::CurrentLine),
        Print(text)
    )?;
    out.flush()?;
    Ok(())
}

/// Block until an action is triggered. With a timeout, return `None` once it has elapsed.
fn wait_for_action(timeout: Option<Duration>) -> ViuResult<Option<Action>> {
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !event::poll(remaining)? {
                return Ok(None);
            }
        }
        if let Some(action) = event_action(event::read()?) {
            return Ok(Some(action));
        }
    }
}

fn event_action(event: Event) -> Option<Action> {
    match event {
        Event::Key(key) => key_action(key),
        Event::Resize(..) => Some(Action::Redraw),
        _ => None,
    }
}

fn key_action(key: KeyEvent) -> Option<Action> {
    // Windows reports both presses and releases
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('c') => Some(Action::Quit),
            _ => None,
        };
    }
    match key.code {
        KeyCode::Right | KeyCode::PageDown | KeyCode::Char('l' | 'n' | '>' | ' ') => {
            Some(Action::Next)
        }
        KeyCode::Left | KeyCode::PageUp | KeyCode::Backspace | KeyCode::Char('h' | 'p' | '<') => {
            Some(Action::Prev)
        }
        KeyCode::Home | KeyCode::Char('g') => Some(Action::First),
        KeyCode::End | KeyCode::Char('G') => Some(Action::Last),
        KeyCode::Esc | KeyCode::Char('q') => Some(Action::Quit),
        _ => None,
    }
}

/// Compute the new index after a navigation action. Navigation stops at both ends.
fn navigate(idx: usize, len: usize, action: Action) -> usize {
    match action {
        Action::Next => (idx + 1).min(len - 1),
        Action::Prev => idx.saturating_sub(1),
        Action::First => 0,
        Action::Last => len - 1,
        Action::Quit | Action::Redraw => idx,
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn test_key_actions() {
        let none = KeyModifiers::NONE;
        assert_eq!(key_action(press(KeyCode::Right, none)), Some(Action::Next));
        assert_eq!(
            key_action(press(KeyCode::Char('>'), none)),
            Some(Action::Next)
        );
        assert_eq!(key_action(press(KeyCode::Left, none)), Some(Action::Prev));
        assert_eq!(
            key_action(press(KeyCode::Char('h'), none)),
            Some(Action::Prev)
        );
        assert_eq!(key_action(press(KeyCode::Home, none)), Some(Action::First));
        assert_eq!(
            key_action(press(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            Some(Action::Last)
        );
        assert_eq!(
            key_action(press(KeyCode::Char('q'), none)),
            Some(Action::Quit)
        );
        assert_eq!(
            key_action(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Quit)
        );
        assert_eq!(key_action(press(KeyCode::Char('x'), none)), None);

        let mut release = press(KeyCode::Right, none);
        release.kind = KeyEventKind::Release;
        assert_eq!(key_action(release), None);

        assert_eq!(event_action(Event::Resize(80, 24)), Some(Action::Redraw));
    }

    #[test]
    fn test_navigate_clamps() {
        assert_eq!(navigate(0, 3, Action::Prev), 0);
        assert_eq!(navigate(0, 3, Action::Next), 1);
        assert_eq!(navigate(2, 3, Action::Next), 2);
        assert_eq!(navigate(1, 3, Action::First), 0);
        assert_eq!(navigate(0, 3, Action::Last), 2);
    }

    #[test]
    fn test_collect_files() {
        let files = collect_files(&["img"], false).unwrap();
        let mut sorted = files.clone();
        sorted.sort();
        assert_eq!(files, sorted);
        assert!(files.iter().any(|f| f.ends_with("lights.jpg")));
        // files without an image extension are skipped when found in a directory...
        assert!(!files.iter().any(|f| f.ends_with("bfa")));

        // ...but kept when passed explicitly
        let files = collect_files(&["img/bfa", "img/lights.jpg"], false).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn test_load_without_extension() {
        let view = Config::test_config().viuer_config;
        assert!(matches!(
            load(Path::new("img/bfa"), &view, false, false),
            Content::Still(_)
        ));
        assert!(matches!(
            load(Path::new("img/giphy.gif"), &view, false, false),
            Content::Animated(_)
        ));
        assert!(matches!(
            load(Path::new("img/giphy.gif"), &view, false, true),
            Content::Still(_)
        ));
        assert!(matches!(
            load(Path::new("Cargo.toml"), &view, false, false),
            Content::Failed(_)
        ));
    }
}
