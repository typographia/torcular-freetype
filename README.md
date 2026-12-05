# torcular-freetype

FreeType outline-hinting bridge for Torcular, the PDF engine from
[Typographia](https://github.com/typographia).  It is the only crate that touches
the FreeType C API, and it implements pdfium's glyph pipeline: a 64px face,
transform-matrix scaling and TrueType bytecode hinting.

Licensed under MIT OR Apache-2.0.
