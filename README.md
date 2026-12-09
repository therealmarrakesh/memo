# Memo

A plain-text notepad for Windows 11.

Memo keeps the familiar look and feel of a modern Windows notepad, without cluttering it with things you don't need.

![Memo on Windows 11](assets/screenshot.png)

## Features

- **Familiar Notepad essentials:** Standard shortcuts, keytips, Find & Replace, Go To Line, Word Wrap, and Zoom.
- **Chrome-style tabs:** Drag tabs to reorder, tear them out into live windows, or merge them into another window.
- **Built for large files:** Opens, edits, searches, and replaces in large files smoothly without freezing the UI.
- **Plain-text encodings and full Unicode:** Preserves your file's encoding and line endings, with proper support for international scripts, emoji, and IME input.

## Download

Get the single self-contained `Memo.exe` from the [latest release](https://github.com/therealmarrakesh/memo/releases/latest). No installer required.

`Memo.exe` is not code-signed, so Windows SmartScreen may prompt on first run (**More info -> Run anyway**).

---

## Design

Memo is written in Rust directly against Win32, Direct2D 1.1, DirectWrite, and DirectComposition, with no GUI framework and no source-level dependencies.

## Building

Requires a Rust MSVC toolchain (edition 2024, Rust 1.91+) and the Windows 10/11 SDK (`build.rs` locates `rc.exe` automatically).

```powershell
cargo build --release
cargo test
```

---

Copyright (c) 2026 therealmarrakesh. All rights reserved.
