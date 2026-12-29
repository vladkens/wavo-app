## v0.5.6 – 2026-12-29

### Features

- Added GigaAM v4 Dev, a model for developers' Russian with English terms, with [wavo 0.11](https://github.com/vladkens/wavo/releases/tag/v0.11.0); whoever added it by link keeps it and their choice (#138)

### Fixes

- Fixed Accessibility allowed while Wavo runs not being seen until a restart, always on macOS 27.3+ and now and then on older ones; if it still isn't seen, Permissions offers to restart Wavo (#138)
- Fixed a wrong word in Hebrew with Whisper on recent Intel and AMD processors (#138)

### Improvements

- Improved speed with wavo 0.11: nearly 2× with GigaAM v3 and Parakeet v3 on Intel and AMD processors with VNNI, about 2× on AMD graphics under Linux, 1.2–1.4× on NVIDIA (#138)
- Made the window open on Permissions while dictation can't work, also at launch (#138)
- Made the version, Check for Updates and the links show under every page of the settings (#138)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.5...v0.5.6

---

## v0.5.5 – 2026-12-28

### Features

- Added a shortcut that inserts the last dictation where you type now, ⌥⇧Space (Ctrl+Alt+Shift+Space on Windows and Linux): when the focus moved and the text wasn't pasted, the overlay names it; change it or turn it off in General → Insert last dictation (#134)

### Fixes

- Fixed typing into other apps on a Mac with a keyboard layout of its own: System Settings showed no "Allow" window, and Safari, Notes, Mail, TextEdit and similar apps got no text (#135)
- Fixed typing staying off after Wavo Input was deleted by hand and installed again (#135)
- Fixed macOS saying that Wavo Input "is not open anymore" after some updates, and typing not working then (#135)
- Fixed Permissions waiting for Allow forever: after 10 seconds it says what to do (#135)

### Improvements

- Made the overlay say when an app has to be reopened once before Wavo can type into it (#135)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.4...v0.5.5

---

## v0.5.4 – 2026-12-27

### Features

- Added typing into other apps on macOS with no Accessibility and without touching the clipboard: turn on "Type into other apps" in Permissions; a single-key shortcut such as fn still needs Accessibility (#130)
- Added "Copy when not pasted" to Advanced → Dictation: whether a text that couldn't be pasted goes to the clipboard (#128)

### Fixes

- Fixed a paste losing an image from the clipboard, or leaving the dictation on it, when the app it was copied from gives its data late (#130)
- Fixed an open System Settings page, such as Sound, showing up as a call (#130)
- Fixed the text of a short update message sitting off-centre in its popover (#129)

### Improvements

- Made Permissions open once after the update for people who paste through Accessibility, to turn on typing; until they do, pasting works as before (#132)
- Added a mark on the Permissions tab while something there needs you, such as a permission or a model to download (#132)
- Explained what Accessibility is still for: a single-key shortcut, and ⌘V where typing fails (#132)
- Put the permissions dictation needs first, and the optional ones at the bottom of the page (#130)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.3...v0.5.4

---

## v0.5.3 – 2026-12-23

### Improvements

- Moved the call notice into a popover under Wavo's icon in the menu bar, its arrow pointing at the icon, with a × to close it, and it can be dragged aside (#126)
- Replaced the Software Update window with a popover at Check for Updates in the settings, which keeps its place from the offer to the restart (#126)
- Removed Remind Me Later and Skip This Version: a found update waits in the menu, and a newer release takes the place of a failed one (#126)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.2...v0.5.3

---

## v0.5.2 – 2026-12-23

### Fixes

- Fixed the star request showing right after the update to people with 50 dictations already: it counts only new dictations and meetings (#122)
- Fixed the clipboard getting a dictation's text whenever a paste was refused, such as after switching to another window: with auto-paste on, the text stays in Dictations and the clipboard is left alone (#123)
- Fixed pasting setup on macOS 27.3, which asks nothing: Permissions shows the steps in System Settings and opens it (#124)

### Improvements

- Added "Already Starred" to the star request; its × only puts it off until a later release (#122)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.1...v0.5.2

---

## v0.5.1 – 2026-12-21

### Features

- Added a one-time request for a star on GitHub, after 50 dictations or the first meeting transcript; either answer hides it for good (#116)
- Added a spinner under a meeting's live text while what was said waits to be transcribed (#118)

### Fixes

- Fixed the live text that couldn't be turned off: "Show the text while speaking" is back in Advanced → HUD (#115)
- Fixed the version in the settings' footer, smaller than the links beside it (#115)
- Fixed "0s" as the length of a meeting being recorded, in the sidebar's day and the footer (#118)
- Fixed the end of a microphone pause getting into a meeting's recording on a busy computer (#121)

### Improvements

- Moved the call notice to Wavo's icon in the menu bar or the taskbar, from the screen's top edge (#120)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.5.0...v0.5.1

---

## v0.5.0 – 2026-12-21

### Breaking Changes

- Removed 10 of the 23 settings: what they set is now the same for everyone (#108)

### Features

- Added meetings: Record Meeting in the tray records a call, your microphone as "Me" and the computer's sound as "Them", and transcribes it after Stop; dictation keeps working during it, and nothing leaves the computer (#101)
- Added speakers in meetings: two or more voices in "Them" become "Them 1", "Them 2"…, and you can name them (#104, #108)
- Added Record calls (beta) on macOS, Windows and Linux: when an app uses the microphone and plays sound for 5 s, Wavo asks whether to record the call, or records it, and stops when the call ends (#106, #108, #110)
- Added live text while a meeting records, and transcribing a meeting again with another model (#108)
- Added `wavo-app meeting start|stop|pause-mic|resume-mic`, for scripts and call apps' hooks (#101)
- Added a model of your own from a Hugging Face link (#108)

### Improvements

- Redesigned Wavo as one window: dictations and meetings side by side, each a searchable list by day, with the settings behind the gear (#108)
- Improved the tray menu: shorter, with a red icon while a meeting records (#108)
- Improved the slow microphone warning: it comes at 100 ms over the microphone's usual start instead of 200 ms, before first words are lost (#102)

### Fixes

- Fixed the Secure Input warning staying in the tray after a sleep until the menu was opened (#103)
- Fixed model names in the menu's warnings, such as "Gigaam-v3" for GigaAM v3; the model transcribing in place of a missing one can now be chosen with Use (#109)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.4.0...v0.5.0

---

## v0.4.0 – 2026-12-04

### Features

- Added Wavo's interface in 12 more languages: Deutsch, Español, Français, Italiano, 日本語, 한국어, Polski, Português (Brasil), Русский, Türkçe, Українська and 简体中文, chosen in Advanced → App → Language (#75)
- Added GigaAM v4, a model for Russian and English, and GigaAM Multilingual v2, for 21 languages, both on the Neural Engine on a Mac, with [wavo 0.7](https://github.com/vladkens/wavo/releases/tag/v0.7.0) (#97)
- Added a build for Intel Macs, `Wavo-<version>-macos-x86_64.dmg`, not yet tested on one (#78, by @tyetladd)
- Added paste on Hyprland and Sway (#96)

### Improvements

- Improved the recommended models with [wavo](https://github.com/vladkens/wavo)'s new scores: GigaAM v4 for Russian, Multilingual v2 for Kazakh, Kyrgyz and Uzbek, and a first usable one for Georgian; a model you chose stays chosen (#97)
- Improved GigaAM v3's accuracy on the Neural Engine, with [wavo 0.7](https://github.com/vladkens/wavo/releases/tag/v0.7.0) (#97)
- Improved "Keyboard layout" on Linux: it follows the layout on Cinnamon, Xfce and MATE under X11 too (#80)
- Improved a paste that fails, as when the focus moves to another window during a dictation: the text stays on the clipboard even with "Keep the text on the clipboard" off (#94, by @kalpakprod)

### Fixes

- Fixed paste on GNOME 42 under Wayland (Ubuntu 22.04), where Ctrl+V pasted the previous clipboard; GNOME before 43 asks to allow pasting at each start (#80)
- Fixed tiny windows on Linux with a larger text scale, such as 1.5× text on Linux Mint (#80)
- Fixed the HUD's place on X11 after a keyboard layout switch (#80)
- Fixed Check for Updates saying "You're up to date!" when the update feed was broken: it shows the error now (#88)
- Fixed words glued together on long dictations with GigaAM's character models, with [wavo 0.6](https://github.com/vladkens/wavo/releases/tag/v0.6.0) (#97)
- Fixed History showing a model's file name instead of its name (#98)
- Fixed the tray's Model menu offering a switch while the keyboard layout picks the model (#98)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.3.0...v0.4.0

---

## v0.3.0 – 2026-11-14

### Features

- Added "Keyboard layout" to Language: each dictation is in the language of the layout in use, with its own model per language, on macOS, Windows, and Linux under GNOME and Plasma (#69)
- Added "Show the text while speaking" in Advanced → HUD, on by default on a Mac or with a discrete GPU: the HUD shows the words as you speak, so a wrong word or language is seen before the stop; on a slow GPU it waits as long as each pass took (#70)
- Added parakeet-uk, a model for Ukrainian and English, with wavo 0.5 (#72)
- Added gigaam-multilingual, a model for Kazakh, Kyrgyz and Uzbek, with wavo 0.5: it writes lowercase without punctuation, so Models offers it only where no model with punctuation does nearly as well (#72)
- Added Russian numbers in digits to "Clean up the text": "семьдесят шестой" becomes "76-й", "два миллиона триста тысяч" becomes "2300000", and "1 000" becomes "1000" (#71)

### Fixes

- Fixed the "Microphone is slow to start" warning staying after the microphone was unplugged or another one was chosen (#68)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.2.0...v0.3.0

---

## v0.2.0 – 2026-11-09

### Features

- Added dictation on Mac accounts that can't allow Accessibility: the text goes to the clipboard, ready to paste with ⌘V (#55)
- Added "Until Wavo quits" to Keep the history: nothing is written to disk, and the dictations are gone when Wavo quits (#63)
- Added Delete All in Advanced to delete the saved history and its recordings (#63)
- Added each model's accuracy and speed in the chosen language to the Models page, with a recommended model (#60)
- Added "Clean up the text", on by default: a space after each paste, a lowercase start when you go on with a sentence, and "um", "uh" and the like left out in English and Russian (#61)
- Added a gradient look for the HUD, with a switch back to the plain one (#59)
- Added a warning in the menu when a USB microphone gets slow to start, so the start of a phrase isn't lost (#56)
- Added Copy Recording Path and Show in Finder to a dictation's menu in History (#53)

### Improvements

- Improved the Models page: models made for the chosen language come first, models that run on the Neural Engine say ANE, several models can be deleted at once, and models that make too many errors in a language are folded away and never recommended (#53, #60, #64)
- Improved the menu: it says when transcription runs on a GPU emulated on the CPU and is slow (#53)

### Fixes

- Fixed Wavo staying on the GPU with about 400 MB of memory after the model was reloaded, until a restart, while the Neural Engine was on (#62)

**Full Changelog**: https://github.com/vladkens/wavo-app/compare/v0.1.0...v0.2.0

---

## v0.1.0 – 2026-10-31

First release of Wavo, a dictation app for macOS, Windows and Linux.

### Features

- Added dictation into any app: hold the hotkey and speak, or tap it to start and stop.
- Added offline speech recognition in about 100 languages, on the GPU or a Mac's Neural Engine.
- Added fast transcription: a minute of speech in under a second on an M2 Mac.
- Added the menu bar and tray app, with recent dictations and a small indicator while you speak.
- Added automatic microphone choice that prefers a USB microphone over a Bluetooth headset.
- Added a searchable history with playback, re-transcription with another model, and import from Handy.
- Added updates in place from the menu.
- Added installers: a signed DMG for Apple Silicon, Windows setups for x64 and ARM64, and an AppImage and a .deb for Linux.

**Full Changelog**: https://github.com/vladkens/wavo-app/commits/v0.1.0
