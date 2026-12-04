//! Trilingual PDF renderer (fa/ar/en on one A4 page) — the certificate
//! and the donation receipt (ADR-191).
//!
//! Line-for-line port of the original's `app/modules/lms/certificates.py`
//! (`render_certificate_pdf`, `_fonts`, `_rtl`, `_ltr_embed`,
//! `_mixed_line`) and `app/modules/finance/receipts.py`
//! (`render_receipt_pdf`). Same page size (reportlab `A4`), same frame,
//! same fonts, same sizes, same baselines (`y` walks down from
//! `height - 110` by the same steps), same centring rule
//! (`drawCentredString`: `x = cx - width / 2`).
//!
//! Text pipeline, mapped from the Python one:
//! - Python `_rtl(text)`: a string with no Arabic-script character is
//!   drawn untouched; otherwise `arabic_reshaper.reshape` (joining forms)
//!   then `python-bidi get_display` (visual order). Here: the same
//!   "has Arabic script" test, then `unicode-bidi` (UAX #9, paragraph
//!   direction from the first strong character, like python-bidi's
//!   default) splits the line into visual runs and `rustybuzz` shapes
//!   each run in its direction — the joining forms reshaper picked are
//!   what the font's GSUB `init/medi/fina` produce.
//! - A string with no Arabic script is drawn glyph by glyph through the
//!   font's `cmap` with its plain advances — exactly what reportlab's
//!   `drawString` does (no kerning, no ligatures). A character the font
//!   lacks draws glyph 0 (`.notdef`), as reportlab does.
//! - `_ltr_embed` wraps a value in LRE…PDF; unicode-bidi honours the
//!   explicit embedding the same way (the controls draw nothing).
//!
//! Fonts are the system fonts the Python image used, looked up at the
//! same paths in the same order (Noto Sans Arabic, then Noto Naskh
//! Arabic, for fa/ar; DejaVu Sans for Latin). Missing fonts are an
//! error (Python raises `RuntimeError`), and like `lru_cache` only a
//! successful load is cached. The Docker image copies these files in;
//! CI installs `fonts-noto-core fonts-dejavu-core`.
//!
//! Byte-identical output is impossible (different PDF writer); the
//! equivalence proof is `pdftotext` text plus the rendered layout.

use std::sync::{Arc, Mutex};

use krilla::color::rgb;
use krilla::geom::{PathBuilder, Point, Rect};
use krilla::page::PageSettings;
use krilla::paint::{Fill, Stroke};
use krilla::text::{Font, GlyphId, KrillaGlyph};
use krilla::Document;
use rustybuzz::ttf_parser;
use unicode_bidi::BidiInfo;

/// `_AR_FONT_CANDIDATES` — Noto Sans Arabic first: unlike Naskh it
/// also has the Latin punctuation (dash, colon).
pub const AR_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf",
];
/// `_LATIN_FONT_CANDIDATES`.
pub const LATIN_FONT_CANDIDATES: &[&str] = &["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"];

/// reportlab `A4` in points.
pub const A4_WIDTH: f32 = 595.275_6;
pub const A4_HEIGHT: f32 = 841.889_8;

/// `_LRE` / `_PDF` (U+202A / U+202C).
const LRE: char = '\u{202a}';
const PDF_POP: char = '\u{202c}';

#[derive(Debug)]
pub struct PdfError(pub String);

impl std::fmt::Display for PdfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PdfError {}

struct LoadedFont {
    data: Arc<Vec<u8>>,
    font: Font,
}

struct Fonts {
    ar: LoadedFont,
    la: LoadedFont,
}

static FONTS: Mutex<Option<Arc<Fonts>>> = Mutex::new(None);

fn load_font(path: &str) -> Result<LoadedFont, PdfError> {
    let bytes = std::fs::read(path).map_err(|e| PdfError(format!("font {path}: {e}")))?;
    let data = Arc::new(bytes);
    ttf_parser::Face::parse(&data, 0).map_err(|e| PdfError(format!("font {path}: {e}")))?;
    let font = Font::new(krilla::Data::from(data.clone()), 0)
        .ok_or_else(|| PdfError(format!("font {path}: unsupported")))?;
    Ok(LoadedFont { data, font })
}

/// `_fonts()` — (Arabic font, Latin font), first existing candidate of
/// each list; cached only once both loaded (Python's `lru_cache` does
/// not cache the `RuntimeError`).
fn fonts() -> Result<Arc<Fonts>, PdfError> {
    let mut guard = FONTS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(f) = guard.as_ref() {
        return Ok(f.clone());
    }
    let ar_path = AR_FONT_CANDIDATES
        .iter()
        .find(|p| std::path::Path::new(p).exists());
    let la_path = LATIN_FONT_CANDIDATES
        .iter()
        .find(|p| std::path::Path::new(p).exists());
    let (Some(ar_path), Some(la_path)) = (ar_path, la_path) else {
        return Err(PdfError(
            "arabic/latin system fonts not found for certificate PDF".to_string(),
        ));
    };
    let loaded = Arc::new(Fonts {
        ar: load_font(ar_path)?,
        la: load_font(la_path)?,
    });
    *guard = Some(loaded.clone());
    Ok(loaded)
}

/// True when the fonts the renderer needs are installed (tests use it
/// to skip on a machine without them; production never skips).
pub fn fonts_available() -> bool {
    fonts().is_ok()
}

/// `_has_arabic_script` — U+0600–U+06FF or U+0750–U+077F.
pub fn has_arabic_script(text: &str) -> bool {
    text.chars().any(|ch| {
        ('\u{0600}'..='\u{06FF}').contains(&ch) || ('\u{0750}'..='\u{077F}').contains(&ch)
    })
}

/// `_ltr_embed` — wrap a Latin/digit value in an explicit LTR
/// embedding so an RTL paragraph does not reverse `2026-10-19`.
pub fn ltr_embed(text: &str) -> String {
    format!("{LRE}{text}{PDF_POP}")
}

/// A line ready to draw: glyphs in visual order, the logical text they
/// index into, and the font they belong to.
struct Line<'a> {
    glyphs: Vec<KrillaGlyph>,
    text: String,
    font: &'a LoadedFont,
}

impl Line<'_> {
    /// reportlab `stringWidth` at `size`.
    fn width(&self, size: f32) -> f32 {
        self.glyphs.iter().map(|g| g.x_advance).sum::<f32>() * size
    }
}

/// Plain `cmap` mapping with the font's own advances — reportlab's
/// `drawString` for a string `_rtl` left untouched.
fn plain_glyphs(font: &LoadedFont, text: &str) -> Vec<KrillaGlyph> {
    let Ok(face) = ttf_parser::Face::parse(&font.data, 0) else {
        return Vec::new();
    };
    let upem = f32::from(face.units_per_em());
    let mut out = Vec::new();
    for (idx, ch) in text.char_indices() {
        let gid = face.glyph_index(ch).unwrap_or(ttf_parser::GlyphId(0));
        let adv = face.glyph_hor_advance(gid).unwrap_or(0);
        out.push(KrillaGlyph::new(
            GlyphId::new(u32::from(gid.0)),
            f32::from(adv) / upem,
            0.0,
            0.0,
            0.0,
            idx..idx + ch.len_utf8(),
            None,
        ));
    }
    out
}

/// Shape one directional run with rustybuzz. `offset` is the run's
/// byte offset in the full logical line (glyph text ranges index the
/// full line).
fn shape_run(face: &rustybuzz::Face<'_>, run: &str, offset: usize, rtl: bool) -> Vec<KrillaGlyph> {
    let upem = face.units_per_em() as f32;
    let mut buffer = rustybuzz::UnicodeBuffer::new();
    buffer.push_str(run);
    buffer.guess_segment_properties();
    buffer.set_direction(if rtl {
        rustybuzz::Direction::RightToLeft
    } else {
        rustybuzz::Direction::LeftToRight
    });
    let output = rustybuzz::shape(face, &[], buffer);
    let infos = output.glyph_infos();
    let positions = output.glyph_positions();
    let mut clusters: Vec<usize> = infos.iter().map(|i| i.cluster as usize).collect();
    clusters.sort_unstable();
    clusters.dedup();
    let mut out = Vec::with_capacity(infos.len());
    for (info, pos) in infos.iter().zip(positions.iter()) {
        let start = info.cluster as usize;
        let end = clusters
            .iter()
            .copied()
            .find(|c| *c > start)
            .unwrap_or(run.len());
        out.push(KrillaGlyph::new(
            GlyphId::new(info.glyph_id),
            pos.x_advance as f32 / upem,
            pos.x_offset as f32 / upem,
            pos.y_offset as f32 / upem,
            pos.y_advance as f32 / upem,
            offset + start..offset + end,
            None,
        ));
    }
    out
}

/// `_rtl(text)` + the glyph lookup reportlab does when drawing it.
fn layout<'a>(font: &'a LoadedFont, text: &str) -> Line<'a> {
    if !has_arabic_script(text) {
        return Line {
            glyphs: plain_glyphs(font, text),
            text: text.to_string(),
            font,
        };
    }
    let Some(face) = rustybuzz::Face::from_slice(&font.data, 0) else {
        return Line {
            glyphs: plain_glyphs(font, text),
            text: text.to_string(),
            font,
        };
    };
    let bidi = BidiInfo::new(text, None);
    let mut glyphs = Vec::new();
    for para in &bidi.paragraphs {
        let line = para.range.clone();
        let (levels, runs) = bidi.visual_runs(para, line);
        for run in runs {
            let rtl = levels[run.start].is_rtl();
            let sub = &text[run.clone()];
            // Explicit formatting characters (LRE/PDF…) are removed by
            // rule X9 in python-bidi; drop them here too.
            let clean: String = sub
                .chars()
                .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                .collect();
            if clean.is_empty() {
                continue;
            }
            if clean.len() == sub.len() {
                glyphs.extend(shape_run(&face, sub, run.start, rtl));
            } else {
                // Shape the cleaned run; map its ranges back onto the
                // whole run (good enough for text extraction).
                let mut shaped = shape_run(&face, &clean, 0, rtl);
                for g in &mut shaped {
                    g.text_range = run.clone();
                }
                glyphs.extend(shaped);
            }
        }
    }
    Line {
        glyphs,
        text: text.to_string(),
        font,
    }
}

/// The drawing surface in reportlab coordinates (origin bottom-left).
struct Canvas<'s, 'p> {
    surface: &'s mut krilla::surface::Surface<'p>,
    height: f32,
}

impl Canvas<'_, '_> {
    fn draw_line(&mut self, x: f32, y: f32, line: &Line<'_>, size: f32) {
        if line.glyphs.is_empty() {
            return;
        }
        self.surface.set_stroke(None);
        self.surface.set_fill(Some(Fill::default()));
        self.surface.draw_glyphs(
            Point::from_xy(x, self.height - y),
            &line.glyphs,
            line.font.font.clone(),
            &line.text,
            size,
            false,
        );
    }

    /// `drawCentredString(cx, y, text)`.
    fn draw_centred(&mut self, cx: f32, y: f32, font: &LoadedFont, size: f32, text: &str) {
        let line = layout(font, text);
        let w = line.width(size);
        self.draw_line(cx - w / 2.0, y, &line, size);
    }

    /// `c.rect(x, y, w, h)` stroked with the current colour and width.
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, line_width: f32) {
        let Some(rect) = Rect::from_xywh(x, self.height - (y + h), w, h) else {
            return;
        };
        let mut pb = PathBuilder::new();
        pb.push_rect(rect);
        let Some(path) = pb.finish() else { return };
        self.surface.set_fill(None);
        self.surface.set_stroke(Some(Stroke {
            // setStrokeColorRGB(0.45, 0.32, 0.12)
            paint: rgb::Color::new(115, 82, 31).into(),
            width: line_width,
            ..Default::default()
        }));
        self.surface.draw_path(&path);
        self.surface.set_stroke(None);
    }

    /// `_mixed_line` — one centred bilingual line: the Persian label on
    /// the right (Arabic font), the Latin value on the left (Latin
    /// font), separated by the width of two spaces in the Arabic font.
    #[allow(clippy::too_many_arguments)]
    fn mixed_line(
        &mut self,
        cx: f32,
        y: f32,
        ar: &LoadedFont,
        la: &LoadedFont,
        size: f32,
        label_fa: &str,
        value_latin: &str,
    ) {
        let label = layout(ar, label_fa);
        let value = layout(la, value_latin);
        let gap = layout(ar, "  ").width(size);
        let w_label = label.width(size);
        let w_value = value.width(size);
        let x0 = cx - (w_label + gap + w_value) / 2.0;
        self.draw_line(x0, y, &value, size);
        self.draw_line(x0 + w_value + gap, y, &label, size);
    }

    /// The double frame both documents share.
    fn frame(&mut self, width: f32, height: f32) {
        self.rect(24.0, 24.0, width - 48.0, height - 48.0, 3.0);
        self.rect(32.0, 32.0, width - 64.0, height - 64.0, 1.0);
    }
}

fn render(draw: impl FnOnce(&mut Canvas<'_, '_>, &Fonts)) -> Result<Vec<u8>, PdfError> {
    let f = fonts()?;
    let mut doc = Document::new();
    {
        let settings = PageSettings::from_wh(A4_WIDTH, A4_HEIGHT)
            .ok_or_else(|| PdfError("bad page size".to_string()))?;
        let mut page = doc.start_page_with(settings);
        let mut surface = page.surface();
        {
            let mut canvas = Canvas {
                surface: &mut surface,
                height: A4_HEIGHT,
            };
            draw(&mut canvas, &f);
        }
        surface.finish();
        page.finish();
    }
    doc.finish().map_err(|e| PdfError(format!("pdf: {e:?}")))
}

/// `render_certificate_pdf` — one A4 page with all three languages.
pub fn render_certificate_pdf(
    holder_name: &str,
    course_title_fa: &str,
    course_title_ar: &str,
    course_title_en: &str,
    code: &str,
    issued_date_iso: &str,
) -> Result<Vec<u8>, PdfError> {
    render(|c, f| {
        let (ar, la) = (&f.ar, &f.la);
        let (width, height) = (A4_WIDTH, A4_HEIGHT);
        let cx = width / 2.0;

        // frame
        c.frame(width, height);

        let mut y = height - 110.0;
        // trilingual academy header
        c.draw_centred(cx, y, ar, 22.0, "آکادمی ماتریدی");
        y -= 30.0;
        c.draw_centred(cx, y, ar, 18.0, "أكاديمية الماتريدي");
        y -= 30.0;
        c.draw_centred(cx, y, la, 16.0, "Maturidi Academy");

        y -= 60.0;
        c.draw_centred(cx, y, ar, 28.0, "گواهی پایان دوره");
        y -= 36.0;
        c.draw_centred(cx, y, ar, 22.0, "شهادة إتمام الدورة");
        y -= 36.0;
        c.draw_centred(cx, y, la, 20.0, "Certificate of Completion");

        y -= 70.0;
        c.draw_centred(cx, y, ar, 20.0, holder_name);

        y -= 50.0;
        c.draw_centred(cx, y, ar, 14.0, &format!("دوره: {course_title_fa}"));
        y -= 28.0;
        c.draw_centred(cx, y, ar, 14.0, &format!("الدورة: {course_title_ar}"));
        y -= 28.0;
        c.draw_centred(cx, y, la, 13.0, &format!("Course:  {course_title_en}"));

        y -= 70.0;
        c.draw_centred(cx, y, la, 12.0, &format!("Verification code: {code}"));
        y -= 24.0;
        // bilingual line: Persian label in the Arabic font (right),
        // Latin value in the Latin font (left)
        c.mixed_line(cx, y, ar, la, 12.0, "کد رهگیری:", code);
        y -= 24.0;
        c.draw_centred(
            cx,
            y,
            ar,
            12.0,
            &format!("تاریخ صدور: {}", ltr_embed(issued_date_iso)),
        );
    })
}

/// Python `f"{amount:,}"` — thousands separated by commas.
pub fn format_thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// The receipt's fields (`render_receipt_pdf` keyword arguments).
pub struct ReceiptFields<'a> {
    pub donor_name: &'a str,
    pub campaign_title_fa: &'a str,
    pub campaign_title_ar: &'a str,
    pub campaign_title_en: &'a str,
    pub amount_irr: i64,
    pub gateway: &'a str,
    pub gateway_reference: &'a str,
    pub intent_id: &'a str,
    pub receipt_id: &'a str,
    pub paid_at_iso: &'a str,
}

/// `render_receipt_pdf` — one trilingual A4 page.
pub fn render_receipt_pdf(r: &ReceiptFields<'_>) -> Result<Vec<u8>, PdfError> {
    render(|c, f| {
        let (ar, la) = (&f.ar, &f.la);
        let (width, height) = (A4_WIDTH, A4_HEIGHT);
        let cx = width / 2.0;

        c.frame(width, height);

        let mut y = height - 110.0;
        c.draw_centred(cx, y, ar, 22.0, "آکادمی ماتریدی");
        y -= 30.0;
        c.draw_centred(cx, y, ar, 18.0, "أكاديمية الماتريدي");
        y -= 30.0;
        c.draw_centred(cx, y, la, 16.0, "Maturidi Academy");

        y -= 60.0;
        c.draw_centred(cx, y, ar, 26.0, "رسید اهدا");
        y -= 34.0;
        c.draw_centred(cx, y, ar, 20.0, "إيصال التبرع");
        y -= 34.0;
        c.draw_centred(cx, y, la, 18.0, "Donation Receipt");

        y -= 60.0;
        let donor = if r.donor_name.is_empty() {
            "اهداکنندهٔ گرامی"
        } else {
            r.donor_name
        };
        c.draw_centred(cx, y, ar, 18.0, donor);

        y -= 46.0;
        c.draw_centred(cx, y, ar, 13.0, &format!("کمپین: {}", r.campaign_title_fa));
        y -= 26.0;
        c.draw_centred(cx, y, ar, 13.0, &format!("الحملة: {}", r.campaign_title_ar));
        y -= 26.0;
        c.draw_centred(
            cx,
            y,
            la,
            12.0,
            &format!("Campaign:  {}", r.campaign_title_en),
        );

        y -= 46.0;
        let amount_str = format!("{} IRR", format_thousands(r.amount_irr));
        c.mixed_line(cx, y, ar, la, 14.0, "مبلغ:", &amount_str);
        y -= 30.0;
        c.draw_centred(
            cx,
            y,
            ar,
            13.0,
            &format!("تاریخ پرداخت: {}", ltr_embed(r.paid_at_iso)),
        );

        y -= 60.0;
        c.draw_centred(cx, y, la, 11.0, &format!("Gateway: {}", r.gateway));
        y -= 22.0;
        c.mixed_line(cx, y, ar, la, 11.0, "کد رهگیری درگاه:", r.gateway_reference);
        y -= 22.0;
        c.mixed_line(cx, y, ar, la, 11.0, "شناسهٔ رسید:", r.receipt_id);
        y -= 22.0;
        c.mixed_line(cx, y, ar, la, 11.0, "شناسهٔ پرداخت:", r.intent_id);
    })
}

/// Python `datetime.isoformat()` of an aware UTC timestamp:
/// `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` (microseconds only when non-zero).
pub fn py_isoformat_utc(t: &chrono::DateTime<chrono::Utc>) -> String {
    use chrono::Timelike;
    if t.nanosecond() / 1000 == 0 {
        t.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!(
            "{}.{:06}+00:00",
            t.format("%Y-%m-%dT%H:%M:%S"),
            t.nanosecond() / 1000 % 1_000_000
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1000), "1,000");
        assert_eq!(format_thousands(1234567), "1,234,567");
        assert_eq!(format_thousands(-50000), "-50,000");
    }

    #[test]
    fn arabic_detection() {
        assert!(has_arabic_script("دوره: X"));
        assert!(!has_arabic_script("Course: X"));
        assert!(has_arabic_script("\u{0750}"));
    }

    #[test]
    fn isoformat() {
        use chrono::TimeZone;
        let t = chrono::Utc.with_ymd_and_hms(2026, 10, 19, 8, 5, 3).unwrap();
        assert_eq!(py_isoformat_utc(&t), "2026-10-19T08:05:03+00:00");
        let t2 = t + chrono::Duration::microseconds(1234);
        assert_eq!(py_isoformat_utc(&t2), "2026-10-19T08:05:03.001234+00:00");
    }

    #[test]
    fn renders_when_fonts_installed() {
        if !fonts_available() {
            eprintln!("skip: system fonts not installed");
            return;
        }
        let pdf = render_certificate_pdf(
            "کاربر آزمایشی",
            "عقاید",
            "العقائد",
            "Creed",
            "MA-2026-ABCDEF12",
            "2026-10-19",
        )
        .expect("certificate renders");
        assert!(pdf.starts_with(b"%PDF"));
        let receipt = render_receipt_pdf(&ReceiptFields {
            donor_name: "",
            campaign_title_fa: "—",
            campaign_title_ar: "—",
            campaign_title_en: "—",
            amount_irr: 1_500_000,
            gateway: "zarinpal",
            gateway_reference: "REF-1",
            intent_id: "00000000-0000-0000-0000-000000000001",
            receipt_id: "00000000-0000-0000-0000-000000000002",
            paid_at_iso: "2026-10-19T08:05:03+00:00",
        })
        .expect("receipt renders");
        assert!(receipt.starts_with(b"%PDF"));
    }
}
