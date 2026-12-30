# Third-party notices

IronMemo Recorder for Windows is proprietary software
(`LicenseRef-IronMemo-Proprietary`). This file lists the third-party libraries
bundled with the installer, their licences, and the obligations they place on
redistribution.

## LAME 3.100 (MP3 encoder) — LGPL-3.0

The MP3 export feature (D149) statically links LAME 3.100 through the Rust
crates [`mp3lame-encoder`](https://github.com/DoumanAsh/mp3lame-encoder) and
[`mp3lame-sys`](https://github.com/DoumanAsh/mp3lame-sys). Both are licensed
under the GNU Lesser General Public License, version 3.0 or later
(**LGPL-3.0-or-later**). The full text of LGPL-3.0 and GPL-3.0 is available at
<https://www.gnu.org/licenses/lgpl-3.0.txt> and
<https://www.gnu.org/licenses/gpl-3.0.txt>.

LAME upstream: <https://lame.sourceforge.io/>.

### LGPL-3.0 compliance (section 4(d)(1): "Corresponding Source" option)

This application is distributed with LAME statically linked. LGPL-3.0 §4(d)
offers two ways to satisfy the relinking obligation. We use option **(d)(1)**:

> Convey the Minimal Corresponding Source under the terms of this License,
> and the Corresponding Application Code in a form suitable for, and under
> terms that permit, the user to recombine or relink the Application with a
> modified version of the Linked Version to produce a modified Combined Work,
> in the manner specified by section 6 of the GNU GPL for conveying
> Corresponding Source.

The **Minimal Corresponding Source** (LAME 3.100) is the upstream source at
<https://lame.sourceforge.io/download.php> and the unchanged copy bundled
inside the `mp3lame-sys` crate (crates.io version pinned in `Cargo.lock`).
This IronMemo Recorder build does not modify LAME.

The **Corresponding Application Code** is the full IronMemo Recorder for
Windows source tree, published at
<https://github.com/PMtech-am/ironmemo-windows-app> (public repository).
Instructions for rebuilding the application against a modified LAME are in
[REBUILDING.md](REBUILDING.md).

## Other bundled libraries

See `Cargo.lock` for the exact versions of every Rust crate linked into the
binary. Permissive-licensed crates (MIT, Apache-2.0, BSD, ISC) impose no
redistribution obligations beyond keeping their copyright notices, which the
cargo build chain records in the final binary's embedded metadata.

## How to replace this notice

If you fork or rebuild this software and change the set of third-party
libraries, update this file and `REBUILDING.md` accordingly.
