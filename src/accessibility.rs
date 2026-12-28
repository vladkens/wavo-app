// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Whether Wavo has Accessibility, and Wavo started again where that doesn't show. macOS keeps its
//! public checks' answer for a running app, so one allowed in System Settings may read denied until
//! it's restarted. Wavo asks tccd itself, by a private call of the TCC framework
//! (`TCCAccessPreflightWithAuditToken`: the answer now, no prompt); where macOS lacks it, nimbo's
//! check answers. Either way Permissions offers the restart to a person who comes back from System
//! Settings with Accessibility still missing.

use nimbo::permissions;

/// Asks nothing of the person.
pub fn allowed() -> bool {
  match tcc::allowed() {
    Some(true) => true,
    // Not nimbo's check: refused, it brings up the system's dialog before macOS 27.3.
    Some(false) => {
      tcc::list();
      false
    }
    None => permissions::accessibility(),
  }
}

/// Set for a Wavo that [reopen] started: it opens on Permissions, where the person was.
const RESTARTED: &str = "WAVO_RESTARTED";

pub fn restarted() -> bool {
  std::env::var_os(RESTARTED).is_some()
}

/// Opens this app's bundle again once this process is gone; the caller quits. Off macOS and outside
/// a bundle there is nothing to open.
#[cfg(target_os = "macos")]
pub fn reopen() -> std::io::Result<()> {
  use std::io::{Error, ErrorKind};
  use std::process::{Command, Stdio};

  let exe = std::env::current_exe()?;
  let app = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"));
  let app = app.ok_or_else(|| Error::new(ErrorKind::NotFound, "not in an app's bundle"))?;
  // The shell outlives Wavo: it waits for this process to go, then runs `open` with the rest.
  let script = "pid=$1; shift; while /bin/kill -0 \"$pid\" 2>/dev/null; do /bin/sleep 0.1; done
    exec /usr/bin/open \"$@\"";
  let mut open = Command::new("/bin/sh");
  open.args(["-c", script, "sh", &std::process::id().to_string(), "-n"]);
  open.args(["--env", &format!("{RESTARTED}=1")]);
  // `open` starts it without this process' environment and folder.
  for name in ["WAVO_HOME", "WAVO_FAKE_MIC", "WAVO_FAKE_SYSTEM", "HF_HOME"] {
    if let Some(path) = std::env::var_os(name).filter(|p| !p.is_empty()) {
      let mut var = std::ffi::OsString::from(format!("{name}="));
      var.push(std::path::absolute(path)?);
      open.arg("--env").arg(var);
    }
  }

  open.arg(app).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(drop)
}

#[cfg(not(target_os = "macos"))]
pub fn reopen() -> std::io::Result<()> {
  Ok(())
}

#[cfg(target_os = "macos")]
mod tcc {
  use std::ffi::{c_int, c_void};
  use std::ptr::null;
  use std::sync::{Once, OnceLock};

  use nimbo::permissions;
  use objc2_core_foundation::CFString;

  /// `audit_token_t`, <mach/message.h>: a process as tccd knows it.
  #[repr(C)]
  #[derive(Clone, Copy)]
  pub(super) struct Token([u32; 8]);

  /// 0 is granted.
  type Preflight =
    unsafe extern "C" fn(service: &CFString, token: Token, options: *const c_void) -> c_int;

  #[link(name = "ApplicationServices", kind = "framework")]
  unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
  }

  // libSystem, <mach/task_info.h>.
  unsafe extern "C" {
    static mach_task_self_: u32;
    fn task_info(task: u32, flavor: u32, info: *mut u32, count: *mut u32) -> c_int;
  }

  /// tccd's answer now; `None` when macOS lacks the call.
  pub(super) fn allowed() -> Option<bool> {
    let (preflight, token) = (preflight()?, token()?);
    let service = CFString::from_static_str("kTCCServiceAccessibility");
    // SAFETY: a service's name, this process' token and no options.
    Some(unsafe { preflight(&service, token, null()) } == 0)
  }

  /// Before macOS 27.3 Apple's own check puts Wavo in System Settings' list, switched off; later
  /// ones have it added there by hand.
  pub(super) fn list() {
    static LISTED: Once = Once::new();
    if permissions::accessibility_prompts() {
      // SAFETY: no arguments, no preconditions.
      LISTED.call_once(|| _ = unsafe { AXIsProcessTrusted() });
    }
  }

  fn preflight() -> Option<Preflight> {
    static CALL: OnceLock<Option<Preflight>> = OnceLock::new();
    *CALL.get_or_init(|| {
      let path = c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC";
      // SAFETY: NUL-terminated names; the library stays open for the process.
      let call = unsafe {
        let lib = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
          return None;
        }

        libc::dlsym(lib, c"TCCAccessPreflightWithAuditToken".as_ptr())
      };
      // SAFETY: the function has this type.
      (!call.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, Preflight>(call) })
    })
  }

  pub(super) fn token() -> Option<Token> {
    const TASK_AUDIT_TOKEN: u32 = 15;
    let (mut token, mut count) = (Token([0; 8]), 8);
    // SAFETY: this task, and a buffer of `count` words.
    let result =
      unsafe { task_info(mach_task_self_, TASK_AUDIT_TOKEN, token.0.as_mut_ptr(), &mut count) };
    (result == 0).then_some(token)
  }

  #[cfg(test)]
  mod tests {
    use super::*;

    /// The private call is still there, and answers for this process: its pid is the token's sixth
    /// word.
    #[test]
    fn tccd_answers() {
      assert_eq!(token().map(|t| t.0[5]), Some(std::process::id()));
      assert!(allowed().is_some());
    }
  }
}

#[cfg(not(target_os = "macos"))]
mod tcc {
  pub(super) fn allowed() -> Option<bool> {
    None
  }

  pub(super) fn list() {}
}
