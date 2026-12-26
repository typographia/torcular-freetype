//! FreeType outline hinting bridge.
//!
//! pdfium's glyph pipeline (cfx_face.cpp:967-1250) renders text from
//! FreeType-hinted outlines: the face sits at a FIXED 64px
//! (`FT_Set_Pixel_Sizes(face, 64, 64)`), the requested size rides in the
//! transform matrix (`matrix.a / 64` in 16.16), TrueType-outline faces
//! load hinted (`FT_LOAD_NO_BITMAP | FT_LOAD_PEDANTIC`, no NO_HINTING)
//! while CFF/Type1 faces add `FT_LOAD_NO_HINTING`, and FreeType applies
//! `FT_Set_Transform` after hinting.  This crate reproduces exactly that
//! for Torcular's TrueType outlines and nothing else —the rasteriser
//! stays Torcular's.
//!
//! This is the only crate allowed to touch the FreeType C API (the
//! workspace forbids `unsafe`); the surface it exposes is safe.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;

/// One outline callback event, in 26.6 FreeType units divided by 64
/// (i.e. text-space units for the requested size).
#[derive(Debug, PartialEq)]
pub enum OutlineEvent {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    QuadTo(f64, f64, f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
}

struct FaceEntry {
    face: freetype_sys::FT_Face,
}

thread_local! {
    static FREETYPE: RefCell<FtState> = RefCell::new(FtState::default());
}

#[derive(Default)]
struct FtState {
    library: Option<freetype_sys::FT_Library>,
    /// Faces keyed by the font bytes' heap address; a viewer releasing a
    /// font frees the bytes and the address can be recycled, so the caller
    /// must `evict_face` when a font's bytes go away.
    faces: HashMap<(usize, u32), FaceEntry>,
}

extern "C" fn move_to(to: *const freetype_sys::FT_Vector, user: *mut std::ffi::c_void) -> i32 {
    let events = unsafe { &mut *(user as *mut Vec<OutlineEvent>) };
    let to = unsafe { &*to };
    events.push(OutlineEvent::MoveTo(to.x as f64 / 64.0, to.y as f64 / 64.0));
    0
}

extern "C" fn line_to(to: *const freetype_sys::FT_Vector, user: *mut std::ffi::c_void) -> i32 {
    let events = unsafe { &mut *(user as *mut Vec<OutlineEvent>) };
    let to = unsafe { &*to };
    events.push(OutlineEvent::LineTo(to.x as f64 / 64.0, to.y as f64 / 64.0));
    0
}

extern "C" fn conic_to(
    control: *const freetype_sys::FT_Vector,
    to: *const freetype_sys::FT_Vector,
    user: *mut std::ffi::c_void,
) -> i32 {
    let events = unsafe { &mut *(user as *mut Vec<OutlineEvent>) };
    let (control, to) = unsafe { (&*control, &*to) };
    events.push(OutlineEvent::QuadTo(
        control.x as f64 / 64.0,
        control.y as f64 / 64.0,
        to.x as f64 / 64.0,
        to.y as f64 / 64.0,
    ));
    0
}

extern "C" fn cubic_to(
    control1: *const freetype_sys::FT_Vector,
    control2: *const freetype_sys::FT_Vector,
    to: *const freetype_sys::FT_Vector,
    user: *mut std::ffi::c_void,
) -> i32 {
    let events = unsafe { &mut *(user as *mut Vec<OutlineEvent>) };
    let (control1, control2, to) = unsafe { (&*control1, &*control2, &*to) };
    events.push(OutlineEvent::CubicTo(
        control1.x as f64 / 64.0,
        control1.y as f64 / 64.0,
        control2.x as f64 / 64.0,
        control2.y as f64 / 64.0,
        to.x as f64 / 64.0,
        to.y as f64 / 64.0,
    ));
    0
}

/// Decodes `gid` from `font_data` the way pdfium does and returns the
/// hinted (or unhinted) outline events in text-space units.  `scale` is
/// the requested em size; the face sits at 64px and the transform carries
/// `scale / 64`, mirroring pdfium's fixed-size face + matrix.  `hinted`
/// mirrors pdfium's `IsTtOt()` gate (TrueType hints, CFF does not) —the
/// caller decides.
pub fn glyph_outline_events(
    font_data: &[u8],
    gid: u32,
    scale: f64,
    hinted: bool,
) -> Option<Vec<OutlineEvent>> {
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let library = *state.library.get_or_insert_with(|| {
            let mut library: freetype_sys::FT_Library = std::ptr::null_mut();
            let error = unsafe { freetype_sys::FT_Init_FreeType(&mut library) };
            if error != 0 {
                return std::ptr::null_mut();
            }
            library
        });
        if library.is_null() {
            return None;
        }
        let key = (font_data.as_ptr() as usize, 0);
        let face = if let Some(entry) = state.faces.get(&key) {
            entry.face
        } else {
            let mut face: freetype_sys::FT_Face = std::ptr::null_mut();
            let error = unsafe {
                freetype_sys::FT_New_Memory_Face(
                    library,
                    font_data.as_ptr(),
                    font_data.len() as freetype_sys::FT_Long,
                    0,
                    &mut face,
                )
            };
            if error != 0 || face.is_null() {
                return None;
            }
            unsafe {
                // pdfium's fixed face size (cfx_face.cpp:555).
                freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64);
            }
            state.faces.insert(key, FaceEntry { face });
            face
        };
        // The face may have been created by glyph_index/face_is_tricky; make
        // sure the shared slot is at pdfium's fixed size before loading.
        unsafe {
            freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64);
        }
        // The transform carries the requested size: matrix.a = scale / 64
        // in 16.16 (pdfium cfx_face.cpp:1182-1185).
        let fixed = |value: f64| (value / 64.0 * 65536.0).round() as freetype_sys::FT_Long;
        let mut matrix = freetype_sys::FT_Matrix {
            xx: fixed(scale),
            xy: 0,
            yx: 0,
            yy: fixed(scale),
        };
        let mut zero = freetype_sys::FT_Vector { x: 0, y: 0 };
        unsafe {
            freetype_sys::FT_Set_Transform(face, &mut matrix, &mut zero);
            let mut load_flags = freetype_sys::FT_LOAD_NO_BITMAP | freetype_sys::FT_LOAD_PEDANTIC;
            if !hinted {
                load_flags |= freetype_sys::FT_LOAD_NO_HINTING;
            }
            let mut error = freetype_sys::FT_Load_Glyph(face, gid, load_flags);
            if error != 0 && hinted {
                // pdfium's retry (cfx_face.cpp:1216-1223).
                load_flags |= freetype_sys::FT_LOAD_NO_HINTING;
                load_flags &= !freetype_sys::FT_LOAD_PEDANTIC;
                error = freetype_sys::FT_Load_Glyph(face, gid, load_flags);
            }
            if error != 0 {
                return None;
            }
            let slot = (*face).glyph;
            if slot.is_null() || (*slot).format != freetype_sys::FT_GLYPH_FORMAT_OUTLINE {
                return None;
            }
            let outline: *mut freetype_sys::FT_Outline = &mut (*slot).outline;
            let funcs = freetype_sys::FT_Outline_Funcs {
                move_to: move_to as freetype_sys::FT_Outline_MoveToFunc,
                line_to: line_to as freetype_sys::FT_Outline_LineToFunc,
                conic_to: conic_to as freetype_sys::FT_Outline_ConicToFunc,
                cubic_to: cubic_to as freetype_sys::FT_Outline_CubicToFunc,
                shift: 0,
                delta: 0,
            };
            let mut events: Vec<OutlineEvent> = Vec::new();
            let user = &mut events as *mut Vec<OutlineEvent> as *mut std::ffi::c_void;
            let error = freetype_sys::FT_Outline_Decompose(outline, &funcs, user);
            if error != 0 {
                return None;
            }
            Some(events)
        }
    })
}

/// True when FreeType marks the face `FT_FACE_FLAG_TRICKY`: such fonts rely
/// on their native bytecode interpreter, and pdfium's outline path hints only
/// them (cfx_face.cpp:1326-1329: `FT_LOAD_NO_HINTING` unless
/// `IsTtOt() && IsTricky()`).
pub fn face_is_tricky(font_data: &[u8], face_index: u32) -> bool {
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let library = *state.library.get_or_insert_with(|| {
            let mut library: freetype_sys::FT_Library = std::ptr::null_mut();
            let error = unsafe { freetype_sys::FT_Init_FreeType(&mut library) };
            if error != 0 {
                return std::ptr::null_mut();
            }
            library
        });
        if library.is_null() {
            return false;
        }
        let key = (font_data.as_ptr() as usize, face_index);
        let face = if let Some(entry) = state.faces.get(&key) {
            entry.face
        } else {
            let mut face: freetype_sys::FT_Face = std::ptr::null_mut();
            let error = unsafe {
                freetype_sys::FT_New_Memory_Face(
                    library,
                    font_data.as_ptr(),
                    font_data.len() as freetype_sys::FT_Long,
                    face_index as freetype_sys::FT_Long,
                    &mut face,
                )
            };
            if error != 0 || face.is_null() {
                return false;
            }
            // Keep the shared cache at pdfium's fixed 64 px size so a later
            // bitmap or outline call reusing this face is not hinted/scaled
            // at the default size.
            unsafe { freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64) };
            state.faces.insert(key, FaceEntry { face });
            face
        };
        unsafe { freetype_sys::FT_IS_TRICKY(face) }
    })
}

/// Sets a multiple-master face's design coordinates the way pdfium does for a
/// generic substitute (cfx_face.cpp:2095-2130 AdjustVariationParams): the
/// first axis is the weight and the second the width, solved so the glyph's
/// advance matches the requested width (thousandths of an em).  A zero value
/// leaves the axis at its default.
unsafe fn set_mm_design(
    library: freetype_sys::FT_Library,
    face: freetype_sys::FT_Face,
    gid: u32,
    weight: i32,
    dest_width: f64,
) {
    if !freetype_sys::FT_HAS_MULTIPLE_MASTERS(face) {
        return;
    }
    let mut var: *mut freetype_sys::FT_MM_Var = std::ptr::null_mut();
    if freetype_sys::FT_Get_MM_Var(face, &mut var) != 0 || var.is_null() {
        return;
    }
    if (*var).num_axis < 2 {
        freetype_sys::FT_Done_MM_Var(library, var);
        return;
    }
    let axis = (*var).axis;
    let def0 = (*axis).def / 65536;
    let def1 = (*axis.add(1)).def / 65536;
    let min1 = (*axis.add(1)).minimum / 65536;
    let max1 = (*axis.add(1)).maximum / 65536;
    let mut coords: [freetype_sys::FT_Fixed; 2] = [
        if weight > 0 {
            weight as freetype_sys::FT_Fixed
        } else {
            def0 as freetype_sys::FT_Fixed
        },
        def1 as freetype_sys::FT_Fixed,
    ];
    if dest_width > 0.0 {
        let upem = freetype_sys::FT_Long::from((*face).units_per_EM).max(1);
        let advance = |coords: &mut [freetype_sys::FT_Fixed; 2]| -> freetype_sys::FT_Long {
            freetype_sys::FT_Set_MM_Design_Coordinates(face, 2, coords.as_ptr());
            freetype_sys::FT_Load_Glyph(
                face,
                gid,
                freetype_sys::FT_LOAD_NO_SCALE | freetype_sys::FT_LOAD_IGNORE_GLOBAL_ADVANCE_WIDTH,
            );
            let glyph = (*face).glyph;
            if glyph.is_null() {
                return 0;
            }
            freetype_sys::FT_Long::from((*glyph).metrics.horiAdvance) * 1000 / upem
        };
        coords[1] = min1 as freetype_sys::FT_Fixed;
        let min_width = advance(&mut coords);
        coords[1] = max1 as freetype_sys::FT_Fixed;
        let max_width = advance(&mut coords);
        if min_width != max_width {
            let target = dest_width.round() as freetype_sys::FT_Long;
            coords[1] = (min1 + (max1 - min1) * (target - min_width) / (max_width - min_width))
                as freetype_sys::FT_Fixed;
        }
    }
    freetype_sys::FT_Set_MM_Design_Coordinates(face, 2, coords.as_ptr());
    freetype_sys::FT_Done_MM_Var(library, var);
}

/// One rasterised glyph bitmap, in the pixel grid FreeType produced.
pub struct GlyphBitmap {
    /// FreeType's bitmap width.  LCD bitmaps count subpixel columns, so the
    /// pixel width is `width / 3` (FT multiplies the width by three for
    /// `FT_RENDER_MODE_LCD`).
    pub width: u32,
    pub rows: u32,
    /// Row stride in bytes; LCD bitmaps store 3 bytes per pixel.
    pub pitch: u32,
    /// Placement of the bitmap relative to the (sub)pixel origin.
    pub left: i32,
    pub top: i32,
    /// True for `FT_RENDER_MODE_LCD` (3 bytes per pixel), false for the
    /// 8-bit normal antialiasing mask.
    pub lcd: bool,
    pub data: Vec<u8>,
}

/// One rasterised glyph bitmap borrowing a caller-owned scratch buffer.
/// The fields have the same meaning as [`GlyphBitmap`].
pub struct GlyphBitmapRef<'a> {
    pub width: u32,
    pub rows: u32,
    pub pitch: u32,
    pub left: i32,
    pub top: i32,
    pub lcd: bool,
    pub data: &'a [u8],
}

struct GlyphBitmapMeta {
    width: u32,
    rows: u32,
    pitch: u32,
    left: i32,
    top: i32,
    lcd: bool,
}

/// Rasterises `gid` the way pdfium does: the face sits at 64px, the
/// requested glyph transform rides in `FT_Set_Transform` (em units ->
/// device pixels, divided by 64 in 16.16), hinted TrueType faces load
/// hinted and CFF/Type1 faces unhinted, and the outline is rendered with
/// `FT_RENDER_MODE_LCD` (pdfium's display-device text path) or
/// `FT_RENDER_MODE_NORMAL`.
///
/// No subpixel delta is applied: pdfium's `ScopedFaceTransform` passes a
/// null delta, so the LCD bitmap always sits on the integer pixel grid and
/// `CFX_RenderDevice` encodes the fractional origin as the `x_subpixel`
/// channel phase when it composites the run.
pub fn glyph_bitmap(
    font_data: &[u8],
    face_index: u32,
    gid: u32,
    em_to_device: [f64; 4],
    hinted: bool,
    lcd: bool,
) -> Option<GlyphBitmap> {
    glyph_bitmap_mm(font_data, face_index, gid, em_to_device, hinted, lcd, None)
}

/// The same rasteriser with a multiple-master design vector: (weight, width)
/// in thousandths of an em, applied before the glyph is loaded.  Only the
/// generic substitute faces need it: pdfium adjusts the design only for a
/// built-in generic font (cfx_face.cpp:1188-1194).
pub fn glyph_bitmap_mm(
    font_data: &[u8],
    face_index: u32,
    gid: u32,
    em_to_device: [f64; 4],
    hinted: bool,
    lcd: bool,
    mm: Option<(i32, f64)>,
) -> Option<GlyphBitmap> {
    let mut data = Vec::new();
    let meta = rasterise_glyph_bitmap(
        font_data,
        face_index,
        gid,
        em_to_device,
        hinted,
        lcd,
        mm,
        &mut data,
    )?;
    Some(GlyphBitmap {
        width: meta.width,
        rows: meta.rows,
        pitch: meta.pitch,
        left: meta.left,
        top: meta.top,
        lcd: meta.lcd,
        data,
    })
}

/// Rasterises into `data`, clearing and reusing its allocation instead of
/// returning an owned buffer.  Repeated glyph draws can keep one scratch
/// `Vec` per thread and pay no per-glyph allocation.
#[allow(clippy::too_many_arguments)]
pub fn glyph_bitmap_mm_into<'a>(
    font_data: &[u8],
    face_index: u32,
    gid: u32,
    em_to_device: [f64; 4],
    hinted: bool,
    lcd: bool,
    mm: Option<(i32, f64)>,
    data: &'a mut Vec<u8>,
) -> Option<GlyphBitmapRef<'a>> {
    let meta = rasterise_glyph_bitmap(
        font_data,
        face_index,
        gid,
        em_to_device,
        hinted,
        lcd,
        mm,
        data,
    )?;
    Some(GlyphBitmapRef {
        width: meta.width,
        rows: meta.rows,
        pitch: meta.pitch,
        left: meta.left,
        top: meta.top,
        lcd: meta.lcd,
        data: data.as_slice(),
    })
}

#[allow(clippy::too_many_arguments)]
fn rasterise_glyph_bitmap(
    font_data: &[u8],
    face_index: u32,
    gid: u32,
    em_to_device: [f64; 4],
    hinted: bool,
    lcd: bool,
    mm: Option<(i32, f64)>,
    data: &mut Vec<u8>,
) -> Option<GlyphBitmapMeta> {
    data.clear();
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let library = *state.library.get_or_insert_with(|| {
            let mut library: freetype_sys::FT_Library = std::ptr::null_mut();
            if unsafe { freetype_sys::FT_Init_FreeType(&mut library) } != 0 {
                return std::ptr::null_mut();
            }
            library
        });
        if library.is_null() {
            return None;
        }
        let key = (font_data.as_ptr() as usize, face_index);
        let face = if let Some(entry) = state.faces.get(&key) {
            entry.face
        } else {
            let mut face: freetype_sys::FT_Face = std::ptr::null_mut();
            let error = unsafe {
                freetype_sys::FT_New_Memory_Face(
                    library,
                    font_data.as_ptr(),
                    font_data.len() as freetype_sys::FT_Long,
                    face_index as freetype_sys::FT_Long,
                    &mut face,
                )
            };
            if error != 0 || face.is_null() {
                return None;
            }
            unsafe {
                freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64);
            }
            state.faces.insert(key, FaceEntry { face });
            face
        };
        let fixed = |value: f64| (value / 64.0 * 65536.0).round() as freetype_sys::FT_Long;
        let mut matrix = freetype_sys::FT_Matrix {
            xx: fixed(em_to_device[0]),
            xy: fixed(em_to_device[2]),
            yx: fixed(em_to_device[1]),
            yy: fixed(em_to_device[3]),
        };
        if let Some((weight, dest_width)) = mm {
            unsafe { set_mm_design(library, face, gid, weight, dest_width) };
        }
        unsafe {
            freetype_sys::FT_Set_Transform(face, &mut matrix, std::ptr::null_mut());
            let mut load_flags = freetype_sys::FT_LOAD_NO_BITMAP | freetype_sys::FT_LOAD_PEDANTIC;
            if !hinted {
                load_flags |= freetype_sys::FT_LOAD_NO_HINTING;
            }
            let mut error = freetype_sys::FT_Load_Glyph(face, gid, load_flags);
            if error != 0 && hinted {
                load_flags |= freetype_sys::FT_LOAD_NO_HINTING;
                load_flags &= !freetype_sys::FT_LOAD_PEDANTIC;
                error = freetype_sys::FT_Load_Glyph(face, gid, load_flags);
            }
            if error != 0 {
                return None;
            }
            if lcd {
                freetype_sys::FT_Library_SetLcdFilter(library, freetype_sys::FT_LCD_FILTER_DEFAULT);
            }
            let mode = if lcd {
                freetype_sys::FT_RENDER_MODE_LCD
            } else {
                freetype_sys::FT_RENDER_MODE_NORMAL
            };
            if freetype_sys::FT_Render_Glyph((*face).glyph, mode) != 0 {
                return None;
            }
            let slot = (*face).glyph;
            if slot.is_null() {
                return None;
            }
            let bitmap = &(*slot).bitmap;
            if bitmap.width == 0 || bitmap.rows == 0 || bitmap.buffer.is_null() {
                return None;
            }
            let pitch = bitmap.pitch.unsigned_abs();
            let pixels =
                std::slice::from_raw_parts(bitmap.buffer, pitch as usize * bitmap.rows as usize);
            data.extend_from_slice(pixels);
            Some(GlyphBitmapMeta {
                width: bitmap.width as u32,
                rows: bitmap.rows as u32,
                pitch,
                left: (*slot).bitmap_left,
                top: (*slot).bitmap_top,
                lcd: u32::from(bitmap.pixel_mode as u8) == freetype_sys::FT_PIXEL_MODE_LCD,
            })
        }
    })
}

/// Maps a Unicode scalar to the face's glyph index (FT_Get_Char_Index).
pub fn glyph_index(font_data: &[u8], face_index: u32, ch: char) -> Option<u32> {
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let library = *state.library.get_or_insert_with(|| {
            let mut library: freetype_sys::FT_Library = std::ptr::null_mut();
            if unsafe { freetype_sys::FT_Init_FreeType(&mut library) } != 0 {
                return std::ptr::null_mut();
            }
            library
        });
        if library.is_null() {
            return None;
        }
        let key = (font_data.as_ptr() as usize, face_index);
        let face = if let Some(entry) = state.faces.get(&key) {
            entry.face
        } else {
            let mut face: freetype_sys::FT_Face = std::ptr::null_mut();
            let error = unsafe {
                freetype_sys::FT_New_Memory_Face(
                    library,
                    font_data.as_ptr(),
                    font_data.len() as freetype_sys::FT_Long,
                    face_index as freetype_sys::FT_Long,
                    &mut face,
                )
            };
            if error != 0 || face.is_null() {
                return None;
            }
            unsafe { freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64) };
            state.faces.insert(key, FaceEntry { face });
            face
        };
        let index = unsafe { freetype_sys::FT_Get_Char_Index(face, ch as freetype_sys::FT_ULong) };
        (index != 0).then_some(index)
    })
}
/// Maps a PostScript glyph name to the face's glyph index
/// (FT_Get_Name_Index).  A Type 1 face has no Unicode charmap, so this is how
/// its glyphs are addressed, the same way pdfium resolves a Type 1 substitute
/// (its /Encoding yields a glyph name, not a codepoint).
pub fn glyph_index_by_name(font_data: &[u8], face_index: u32, name: &str) -> Option<u32> {
    if name.is_empty() {
        return None;
    }
    let mut buffer = Vec::with_capacity(name.len() + 1);
    buffer.extend_from_slice(name.as_bytes());
    buffer.push(0);
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let library = *state.library.get_or_insert_with(|| {
            let mut library: freetype_sys::FT_Library = std::ptr::null_mut();
            if unsafe { freetype_sys::FT_Init_FreeType(&mut library) } != 0 {
                return std::ptr::null_mut();
            }
            library
        });
        if library.is_null() {
            return None;
        }
        let key = (font_data.as_ptr() as usize, face_index);
        let face = if let Some(entry) = state.faces.get(&key) {
            entry.face
        } else {
            let mut face: freetype_sys::FT_Face = std::ptr::null_mut();
            let error = unsafe {
                freetype_sys::FT_New_Memory_Face(
                    library,
                    font_data.as_ptr(),
                    font_data.len() as freetype_sys::FT_Long,
                    face_index as freetype_sys::FT_Long,
                    &mut face,
                )
            };
            if error != 0 || face.is_null() {
                return None;
            }
            unsafe { freetype_sys::FT_Set_Pixel_Sizes(face, 64, 64) };
            state.faces.insert(key, FaceEntry { face });
            face
        };
        let index = unsafe { freetype_sys::FT_Get_Name_Index(face, buffer.as_ptr() as *const _) };
        (index != 0).then_some(index)
    })
}

/// Drops a cached face when its font bytes go away (the address may be
/// recycled by a different document).
pub fn evict_face(font_data: &[u8]) {
    FREETYPE.with(|state| {
        let mut state = state.borrow_mut();
        let ptr = font_data.as_ptr() as usize;
        let keys: Vec<_> = state
            .faces
            .keys()
            .filter(|(p, _)| *p == ptr)
            .copied()
            .collect();
        for key in keys {
            if let Some(entry) = state.faces.remove(&key) {
                unsafe {
                    freetype_sys::FT_Done_Face(entry.face);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn liberation_sans() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-content/data/fonts/LiberationSans-Regular.ttf"
        ))
        .expect("bundled Liberation Sans")
    }

    #[test]
    fn lcd_bitmap_has_three_bytes_per_pixel() {
        let data = liberation_sans();
        let gid = glyph_index(&data, 0, 'A').expect("glyph index");
        let bitmap =
            glyph_bitmap(&data, 0, gid, [48.0, 0.0, 0.0, 48.0], true, true).expect("lcd bitmap");
        assert!(bitmap.lcd);
        assert!(bitmap.width > 0 && bitmap.rows > 0);
        assert_eq!(bitmap.width % 3, 0);
        assert!(bitmap.pitch >= bitmap.width);
        assert_eq!(
            bitmap.data.len(),
            bitmap.pitch as usize * bitmap.rows as usize
        );
        assert!(bitmap.data.iter().any(|value| *value != 0));
    }

    #[test]
    fn bare_cff_face_loads() {
        let data = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-content/data/fonts/FoxitSans.cff"
        ))
        .expect("bundled Foxit Sans");
        // Bare CFF has no cmap; glyph 1 must still rasterise through the
        // CFF driver.
        let bitmap = glyph_bitmap(&data, 0, 1, [32.0, 0.0, 0.0, 32.0], false, false);
        eprintln!(
            "bare cff bitmap: {:?}",
            bitmap.as_ref().map(|b| (b.width, b.rows))
        );
        assert!(bitmap.is_some());
    }

    #[test]
    fn rotated_bitmap_keeps_its_rotation() {
        // The em -> device matrix is conjugated with diag(1, -1) (negate the
        // y column and y scale), so a 90-degree text matrix must produce a
        // bitmap that is taller than it is wide.  Flattening the rotation
        // (negating only `sy`) would give the untouched upright bitmap.
        let data = liberation_sans();
        let gid = glyph_index(&data, 0, 'W').expect("glyph index");
        let upright = glyph_bitmap(&data, 0, gid, [48.0, 0.0, 0.0, 48.0], true, true)
            .expect("upright bitmap");
        let rotated = glyph_bitmap(&data, 0, gid, [0.0, 48.0, -48.0, 0.0], true, true)
            .expect("rotated bitmap");
        assert!(
            upright.width / 3 > upright.rows,
            "upright {}x{}",
            upright.width / 3,
            upright.rows
        );
        assert!(
            rotated.rows > rotated.width / 3,
            "rotated {}x{}",
            rotated.width / 3,
            rotated.rows
        );
    }

    #[test]
    fn normal_bitmap_is_eight_bit_coverage() {
        let data = liberation_sans();
        let gid = glyph_index(&data, 0, 'A').expect("glyph index");
        let bitmap = glyph_bitmap(&data, 0, gid, [48.0, 0.0, 0.0, 48.0], true, false)
            .expect("normal bitmap");
        assert!(!bitmap.lcd);
        assert_eq!(bitmap.pitch, bitmap.width);
        assert!(bitmap.data.iter().any(|value| *value != 0));
    }

    #[test]
    fn glyph_bitmap_mm_into_matches_owned_and_reuses_its_buffer() {
        let font = liberation_sans();
        let gid = glyph_index(&font, 0, 'A').expect("glyph index");
        let matrix = [48.0, 0.0, 0.0, 48.0];
        let owned = glyph_bitmap(&font, 0, gid, matrix, true, true).expect("owned bitmap");
        let mut scratch = Vec::new();
        for _ in 0..2 {
            let borrowed =
                glyph_bitmap_mm_into(&font, 0, gid, matrix, true, true, None, &mut scratch)
                    .expect("borrowed bitmap");
            assert_eq!(borrowed.width, owned.width);
            assert_eq!(borrowed.rows, owned.rows);
            assert_eq!(borrowed.pitch, owned.pitch);
            assert_eq!(borrowed.left, owned.left);
            assert_eq!(borrowed.top, owned.top);
            assert_eq!(borrowed.lcd, owned.lcd);
            assert_eq!(borrowed.data, owned.data.as_slice());
        }
        let capacity = scratch.capacity();
        glyph_bitmap_mm_into(&font, 0, gid, matrix, true, true, None, &mut scratch)
            .expect("third bitmap");
        assert_eq!(
            scratch.capacity(),
            capacity,
            "reusing the scratch must not allocate again"
        );
        let missing =
            glyph_bitmap_mm_into(&font, 0, u32::MAX, matrix, true, true, None, &mut scratch);
        assert!(missing.is_none());
        assert!(scratch.is_empty());
    }

    fn tricky_font() -> &'static [u8] {
        include_bytes!("../tests/data/tricky.ttf")
    }

    #[test]
    fn freetype_flags_only_the_tricky_test_face() {
        assert!(face_is_tricky(tricky_font(), 0));
        assert!(!face_is_tricky(&liberation_sans(), 0));
    }

    #[test]
    fn hinting_changes_an_ordinary_outline() {
        // A TRICKY face ignores FT_LOAD_NO_HINTING (FreeType needs both
        // NO_HINTING and NO_AUTOHINT to disable it), so the switch is proven
        // on an ordinary face instead.
        let data = liberation_sans();
        let gid = glyph_index(&data, 0, 'H').expect("glyph index");
        let hinted = glyph_outline_events(&data, gid, 64.0, true).expect("hinted outline");
        let unhinted = glyph_outline_events(&data, gid, 64.0, false).expect("unhinted outline");
        assert_ne!(hinted, unhinted);
    }

    #[test]
    fn tricky_face_still_produces_a_hinted_outline() {
        let data = tricky_font();
        let gid = glyph_index(data, 0, 'A').expect("glyph index");
        let events = glyph_outline_events(data, gid, 64.0, true).expect("tricky outline");
        assert!(!events.is_empty());
    }
}
