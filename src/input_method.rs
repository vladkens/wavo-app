// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Wavo's input method ([nimbo::input_method]): the small app in Wavo's bundle that types a
//! dictation into the focused field, with no Accessibility, no administrator and no clipboard
//! (`src/bin/wavo-input.rs`, put in the bundle by `scripts/input-method.py`). The text goes to it
//! first once the person enabled it; a paste is the fallback ([crate::app]'s `GuiOutput`).
//!
//! Its status is read on the main thread (Text Input Sources asserts it) and kept for the
//! session's thread, which types.

use std::borrow::Cow;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use nimbo::input_method::{InputMethod, Status};
use tracing::{info, warn};

/// [Status::Ready] at the last [status].
static READY: AtomicBool = AtomicBool::new(false);

/// The terminals by bundle id: a newline typed there runs the line.
const TERMINALS: &[&str] = &[
  "com.apple.Terminal",
  "com.googlecode.iterm2",
  "com.mitchellh.ghostty",
  "com.github.wez.wezterm",
  "org.alacritty",
  "io.alacritty",
  "net.kovidgoyal.kitty",
  "dev.warp.Warp-Stable",
  "dev.warp.Warp",
  "dev.warp.Warp-Preview",
  "co.zeit.hyper",
  "org.tabby",
  "com.raphaelamorim.rio",
  "dev.commandline.waveterm",
  "com.termius-dmg.mac",
  "com.superlogical.rex",
];

/// The input method in the app's bundle; `None` outside a bundle (`cargo run`) and off macOS.
pub fn bundled() -> Option<&'static InputMethod> {
  static IM: OnceLock<Option<InputMethod>> = OnceLock::new();
  IM.get_or_init(InputMethod::bundled).as_ref()
}

/// Its copy in `~/Library/Input Methods`, named as `scripts/input-method.py` names it ("Wavo
/// Input.app"), for `uninstall`; `None` when there is none.
pub fn installed() -> Option<InputMethod> {
  let home = std::env::var_os("HOME")?;
  let name = format!("{} Input.app", crate::INFO.name());
  InputMethod::at(&Path::new(&home).join("Library/Input Methods").join(name)).ok()
}

/// Its status now, `None` without one; on the main thread.
pub fn status() -> Option<Status> {
  let status = bundled()?.status();
  READY.store(status == Status::Ready, Ordering::Release);
  Some(status)
}

/// It was [Status::Ready] at the last [status]: dictations go to it.
pub fn ready() -> bool {
  READY.load(Ordering::Acquire)
}

/// At launch: a new build of the app brings a new build of it, put over the old one; on the main
/// thread.
pub fn update() {
  let Some(im) = bundled() else { return };
  if im.status() == Status::Outdated {
    match im.install() {
      Ok(()) => info!("input method: updated"),
      Err(e) => warn!("input method: update: {e}"),
    }
  }

  status();
}

/// The person's Enable: installed when it isn't, then allowed (macOS's sheet in System Settings)
/// or selected; on the main thread.
pub fn enable() -> Result<Status, String> {
  let im = bundled().ok_or("no input method in the app")?;
  if matches!(im.status(), Status::NotInstalled | Status::Outdated) {
    im.install().map_err(|e| e.to_string())?;
    info!("input method: installed");
  }

  let now = im.enable().map_err(|e| e.to_string())?;
  info!("input method: enable: {now:?}");
  status();
  Ok(now)
}

/// `text` as it is typed into the app `bundle_id`: in a terminal each run of line breaks becomes a
/// space, as a typed newline runs the line there (a paste's bracketing doesn't guard it).
pub fn for_app<'a>(text: &'a str, bundle_id: &str) -> Cow<'a, str> {
  if !TERMINALS.contains(&bundle_id) || !text.contains(['\n', '\r']) {
    return Cow::Borrowed(text);
  }

  let mut out = String::with_capacity(text.len());
  let mut breaks = false;
  for c in text.chars() {
    match c {
      '\n' | '\r' => breaks = true,
      c => {
        if std::mem::take(&mut breaks) && !out.ends_with(' ') && c != ' ' {
          out.push(' ');
        }

        out.push(c);
      }
    }
  }

  if breaks && !out.is_empty() && !out.ends_with(' ') {
    out.push(' ');
  }

  Cow::Owned(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A terminal gets one space for each run of line breaks, no space doubled; other apps get the
  /// text as it is.
  #[test]
  fn a_terminal_gets_no_newlines() {
    let term = "com.apple.Terminal";
    assert_eq!(for_app("ls\n-la", term), "ls -la");
    assert_eq!(for_app("one.\r\n\r\nTwo. ", term), "one. Two. ");
    assert_eq!(for_app("one. \ntwo", term), "one. two");
    assert_eq!(for_app("one\n", term), "one ");
    assert_eq!(for_app("\n", term), "");
    assert_eq!(for_app("one line ", term), "one line ");
    assert!(matches!(for_app("one line", term), Cow::Borrowed(_)));
    assert_eq!(for_app("a\nb", "com.apple.TextEdit"), "a\nb");
    assert_eq!(for_app("a\nb", ""), "a\nb");
  }
}
