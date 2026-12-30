# Rebuilding IronMemo Recorder (LGPL §4(d)(1) compliance)

This document tells a user how to rebuild IronMemo Recorder for Windows against
a **modified** version of LAME (or any other LGPL-3.0 library this binary
links against). Satisfying this obligation is why the project's source tree is
published at <https://github.com/PMtech-am/ironmemo-windows-app>.

## What you need

- Windows 10 or 11 (for the final installer).
- Visual Studio Build Tools with the "Desktop development with C++" workload
  (provides MSVC's `cl.exe`, Windows SDK and `link.exe`), or the full Visual
  Studio Community.
- Rust toolchain 1.95 or newer (the pinned toolchain in this repository is
  `1.101.0`, installed via `rustup toolchain install 1.101.0`).
- Node.js 24.x (the UI's `npm` tool chain).
- Git.

## Steps

1. **Clone the source tree:**
   ```
   git clone https://github.com/PMtech-am/ironmemo-windows-app
   cd ironmemo-windows-app
   ```

2. **If you want to modify LAME:** replace the bundled LAME sources inside
   `mp3lame-sys`. The easiest path is to patch `mp3lame-sys`'s own source and
   publish your modified crate; then override the dependency in a local
   workspace `[patch.crates-io]` block in the top-level `Cargo.toml`:
   ```toml
   [patch.crates-io]
   mp3lame-sys = { path = "/path/to/your/modified/mp3lame-sys" }
   ```
   This approach is also described upstream at
   <https://github.com/DoumanAsh/mp3lame-sys>.

3. **Install dependencies:**
   ```
   npm --prefix ui install
   ```

4. **Build the release binary:**
   ```
   set RUSTUP_TOOLCHAIN=1.101.0
   npm run tauri build -- --no-bundle
   ```
   The binary lands in `target\release\ironmemo-recorder.exe`.

5. **Rebuild the NSIS/MSI installer** (optional, only if you want an installer
   for distribution):
   ```
   npm run tauri build
   ```

## How this satisfies LGPL-2.0 §6(a) + LGPL-3.0 §4(d)(1)

LAME is distributed under LGPL version 2 (its own `COPYING` file, SPDX
identifier `LGPL-2.0-or-later`). The corresponding relinking obligation is
**LGPL-2.0 section 6(a)**: distribute either the complete machine-readable
source code of the work that uses the library, or a written offer to supply
it, in object code and under terms that let the recipient modify the library
and relink.

The Rust crate wrappers `mp3lame-sys` and `mp3lame-encoder` are themselves
under LGPL-3.0. LGPL-3.0 section 4(d) requires one of two things for
statically linked copyleft libraries: either (d)(0) ship a shared library the
user can swap, or (d)(1) ship the application's complete source code "in a
form suitable for, and under terms that permit, the user to recombine or
relink the Application with a modified version of the Linked Version to
produce a modified Combined Work."

This IronMemo Recorder for Windows build chooses option (d)(1): the full
source tree is public on GitHub, is distributed under terms that permit local
rebuilds (see the `LicenseRef-IronMemo-Proprietary` text in the repository
root — it does not forbid rebuilding from source), and this very document
lists the steps for the rebuild. Together with the source code and the
LGPL-3.0 licence text (<https://www.gnu.org/licenses/lgpl-3.0.txt>), this
satisfies §4(d)(1).

If you distribute a modified binary to third parties, you inherit the same
LGPL obligations for the modified LAME portion. The IronMemo Recorder own
code remains under its proprietary licence; the `LicenseRef-IronMemo-Proprietary`
licence text governs what you can do with that part.
