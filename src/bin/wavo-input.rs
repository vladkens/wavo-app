// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Wavo's input method, the small binary in `Wavo.app/Contents/Library/Input Methods/Wavo
//! Input.app` that types a dictation into the focused field with no Accessibility
//! ([nimbo::input_method]): macOS starts it from that bundle, with no arguments, and it serves.
//! `wavo-input info-plist <id> <name> <executable> <version>` prints the bundle's Info.plist, for
//! `scripts/input-method.py`.

fn main() {
  let args: Vec<String> = std::env::args().skip(1).collect();
  match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
    [] => {
      eprintln!("wavo-input: {}", nimbo::input_method::serve());
      std::process::exit(1);
    }
    ["info-plist", id, name, exe, version] => {
      print!("{}", nimbo::input_method::info_plist(id, name, exe, version));
    }
    _ => {
      eprintln!("usage: wavo-input [info-plist <id> <name> <executable> <version>]");
      std::process::exit(2);
    }
  }
}
