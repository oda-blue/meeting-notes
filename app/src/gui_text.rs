//! Text measurement, soft wrapping/copying and the small Markdown view used by the meeting window.

use crate::gui_theme::*;
use eframe::egui::{self, Align, Color32, FontFamily, FontId, Layout, Margin, Sense, Stroke, Ui};
use std::sync::Arc;

pub(crate) fn bold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

/// Characters that must not start a line / end a line (Japanese line-breaking rules, simplified).
fn no_start(c: char) -> bool {
    "。、．，.,！？!?）)」』】〉》〕｝]}…‥ー々ゝゞっゃゅょぁぃぅぇぉッャュョァィゥェォ・：；:;".contains(c)
}
fn no_end(c: char) -> bool {
    "（(「『【〈《〔｛[{".contains(c)
}

thread_local! {
    static GLYPH_W: std::cell::RefCell<std::collections::HashMap<(char, u32, bool), f32>> = Default::default();
    static JOBS: std::cell::RefCell<std::collections::HashMap<(String, u32, bool, i32), Arc<egui::text::LayoutJob>>> = Default::default();
}
thread_local! {
    /// (up to 3 chars before, up to 3 chars after) of every line break we inserted. The text egui copies from a
    /// selection contains those breaks as "\n"; `strip_soft` takes them out again.
    static SOFT: std::cell::RefCell<std::collections::HashSet<(String, String)>> = Default::default();
    /// Set while the app itself puts text on the clipboard (it must stay exactly as it is).
    static OWN_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Removes the line breaks that `break_lines` inserted from text copied out of a selection.
fn strip_soft(t: &str) -> String {
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::with_capacity(t.len());
    SOFT.with(|soft| {
        let soft = soft.borrow();
        for (i, &c) in chars.iter().enumerate() {
            if c == '\n' {
                let b: String = chars[i.saturating_sub(3)..i].iter().collect();
                let a: String = chars[i + 1..(i + 4).min(chars.len())].iter().collect();
                if !b.is_empty() && !a.is_empty() && soft.iter().any(|(kb, ka)| kb.ends_with(&b) && ka.starts_with(&a)) {
                    continue;
                }
            }
            out.push(c);
        }
    });
    out
}

/// End-of-pass plugin: takes our inserted line breaks out of text that egui copied from a selection.
pub(crate) struct FixCopy;
impl egui::Plugin for FixCopy {
    fn debug_name(&self) -> &'static str {
        "mn_fix_copy"
    }
    fn on_end_pass(&mut self, ui: &mut Ui) {
        if OWN_COPY.with(|f| f.replace(false)) {
            return;
        }
        ui.ctx().output_mut(|o| {
            for c in o.commands.iter_mut() {
                if let egui::OutputCommand::CopyText(t) = c {
                    if t.contains('\n') {
                        *t = strip_soft(t);
                    }
                }
            }
        });
    }
}

/// Puts text on the clipboard exactly as given.
pub(crate) fn copy_raw(ctx: &egui::Context, text: String) {
    OWN_COPY.with(|f| f.set(true));
    ctx.copy_text(text);
}

/// Entries kept in the line-break cache (500 screen lines + one minutes text, with some slack for old widths).
const JOB_CACHE_MAX: usize = 1600;

fn glyph_w(ctx: &egui::Context, c: char, size: f32, b: bool) -> f32 {
    GLYPH_W.with(|m| {
        let mut m = m.borrow_mut();
        *m.entry((c, size.to_bits(), b)).or_insert_with(|| {
            let font = if b { bold_font(size) } else { FontId::new(size, FontFamily::Proportional) };
            ctx.fonts_mut(|f| f.glyph_width(&font, c))
        })
    })
}

/// Breaks `text` (with `**bold**` marks) into lines of at most `width`, measuring every glyph.
/// A line never starts with a closing mark / small kana / long-vowel mark (the previous character moves down with it)
/// and never ends with an opening bracket. Long ASCII runs / URLs are cut where they hit the edge.
fn break_lines(ctx: &egui::Context, text: &str, size: f32, force_bold: bool, width: f32) -> Vec<Vec<(char, bool)>> {
    let mut chars: Vec<(char, bool)> = Vec::new();
    for (i, part) in text.split("**").enumerate() {
        let b = force_bold || i % 2 == 1;
        chars.extend(part.chars().map(|c| (c, b)));
    }
    let mut lines: Vec<Vec<(char, bool)>> = Vec::new();
    let mut line: Vec<(char, bool)> = Vec::new();
    let mut w = 0.0f32;
    for (c, b) in chars {
        if c == '\n' {
            lines.push(std::mem::take(&mut line));
            w = 0.0;
            continue;
        }
        let cw = glyph_w(ctx, c, size, b);
        if w + cw > width && !line.is_empty() {
            let mut carry: Vec<(char, bool)> = Vec::new();
            if no_start(c) {
                while line.len() > 1 && carry.len() < 2 {
                    let l = line.pop().unwrap();
                    carry.insert(0, l);
                    if !no_start(l.0) {
                        break;
                    }
                }
            }
            while line.len() > 1 && line.last().is_some_and(|l| no_end(l.0)) {
                let l = line.pop().unwrap();
                carry.insert(0, l);
            }
            lines.push(std::mem::take(&mut line));
            w = 0.0;
            for (cc, bb) in carry {
                w += glyph_w(ctx, cc, size, bb);
                line.push((cc, bb));
            }
        }
        w += cw;
        line.push((c, b));
    }
    lines.push(line);
    lines
}

fn build_job(ctx: &egui::Context, text: &str, size: f32, color: Color32, force_bold: bool, width: f32) -> Arc<egui::text::LayoutJob> {
    use egui::text::{LayoutJob, TextFormat};
    let key = (text.to_string(), size.to_bits(), force_bold, width as i32);
    if let Some(j) = JOBS.with(|m| m.borrow().get(&key).cloned()) {
        return j;
    }
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY; // our own breaks only
    let lines = break_lines(ctx, text, size, force_bold, width);
    SOFT.with(|soft| {
        let mut soft = soft.borrow_mut();
        for w in lines.windows(2) {
            let b: String = w[0].iter().rev().take(3).map(|x| x.0).collect::<Vec<_>>().into_iter().rev().collect();
            let a: String = w[1].iter().take(3).map(|x| x.0).collect();
            if !b.is_empty() && !a.is_empty() {
                soft.insert((b, a));
            }
        }
    });
    for (li, l) in lines.iter().enumerate() {
        if li > 0 {
            job.append("\n", 0.0, TextFormat { font_id: FontId::new(size, FontFamily::Proportional), color, ..Default::default() });
        }
        let mut i = 0;
        while i < l.len() {
            let b = l[i].1;
            let mut j = i;
            let mut run = String::new();
            while j < l.len() && l[j].1 == b {
                run.push(l[j].0);
                j += 1;
            }
            let font = if b { bold_font(size) } else { FontId::new(size, FontFamily::Proportional) };
            job.append(&run, 0.0, TextFormat { font_id: font, color, ..Default::default() });
            i = j;
        }
    }
    let job = Arc::new(job);
    JOBS.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= JOB_CACHE_MAX {
            m.clear();
            SOFT.with(|s| s.borrow_mut().clear());
        }
        m.insert(key, job.clone());
    });
    job
}

/// A label that wraps at the current available width using `break_lines` (the width and the text decide the
/// result, which is remembered, so unchanged lines cost nothing on the next frame).
pub(crate) fn text_label(ui: &mut Ui, text: &str, size: f32, color: Color32, force_bold: bool) -> egui::Response {
    let width = (ui.available_width() - 2.0).max(20.0);
    let job = build_job(ui.ctx(), text, size, color, force_bold, width);
    ui.add(egui::Label::new((*job).clone()).wrap_mode(egui::TextWrapMode::Extend).selectable(true))
}

fn clean_inline(s: &str) -> String {
    // links [a](b) -> a, inline code marks removed (bold ** is kept)
    let mut out = String::new();
    let mut rest = s;
    while let Some(p) = rest.find('[') {
        let (a, b) = rest.split_at(p);
        if let Some(c) = b.find("](") {
            if let Some(d) = b[c..].find(')') {
                out.push_str(a);
                out.push_str(&b[1..c]);
                rest = &b[c + d + 1..];
                continue;
            }
        }
        out.push_str(a);
        out.push('[');
        rest = &b[1..];
    }
    out.push_str(rest);
    out.replace('`', "")
}

/// Very small Markdown view. Everything wraps at the right edge (no horizontal scrolling):
/// #/##/### headings, `-`/`*` bullets (2 levels), `**bold**`, tables as stacked cards, other marks stripped.
pub(crate) fn render_md(ui: &mut Ui, md: &str) {
    ui.spacing_mut().item_spacing.y = 5.0;
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0;
    let clean = clean_inline;
    while i < lines.len() {
        let l = lines[i].trim_end();
        let t = l.trim_start();
        if t.starts_with('|') {
            let mut rows: Vec<Vec<String>> = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let cells: Vec<String> = lines[i].trim().trim_matches('|').split('|').map(|c| clean(c.trim())).collect();
                let sep = cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '));
                if !sep {
                    rows.push(cells);
                }
                i += 1;
            }
            render_table(ui, &rows);
            continue;
        }
        i += 1;
        let w = ui.available_width();
        if t.is_empty() {
            ui.add_space(2.0);
        } else if let Some(h) = t.strip_prefix("### ") {
            ui.add_space(4.0);
            text_label(ui, &clean(h).replace("**", ""), 15.0, OT_NAME, true);
        } else if let Some(h) = t.strip_prefix("## ") {
            ui.add_space(8.0);
            text_label(ui, &clean(h).replace("**", ""), 16.0, ACTION, true);
            let r = ui.available_rect_before_wrap();
            ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, LINE));
            ui.add_space(2.0);
        } else if let Some(h) = t.strip_prefix("# ") {
            text_label(ui, &clean(h).replace("**", ""), 19.0, TEXT, true);
        } else if let Some(b) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            let level = ((l.len() - t.len()) / 2).min(2) as f32;
            let ind = 6.0 + 16.0 * level;
            let gut = 14.0;
            let tw = (w - ind - gut).max(40.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(ind);
                let (r, _) = ui.allocate_exact_size(egui::vec2(gut, 20.0), Sense::hover());
                let c = egui::pos2(r.center().x - 2.0, r.top() + 10.5);
                if level == 0.0 {
                    ui.painter().circle_filled(c, 2.5, WEAK);
                } else {
                    ui.painter().circle_stroke(c, 2.3, Stroke::new(1.0, WEAK));
                }
                ui.allocate_ui_with_layout(egui::vec2(tw, 10.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(tw);
                    text_label(ui, &clean(b), 14.5, TEXT, false);
                });
            });
        } else {
            text_label(ui, &clean(t), 14.5, TEXT, false);
        }
    }
}

/// A table is shown as one small card per row (never side by side): the longest column as the body,
/// the others as a light "heading: value" line. Two columns: bold first column + text.
fn render_table(ui: &mut Ui, rows: &[Vec<String>]) {
    let Some(head) = rows.first() else { return };
    let n = rows.iter().map(|r| r.len()).max().unwrap_or(1);
    let body = &rows[1..];
    // body column = the one with the longest text (not the first one when there are 3+ columns)
    let main = if n >= 3 {
        (1..n).max_by_key(|&c| body.iter().map(|r| r.get(c).map(|x| x.chars().count()).unwrap_or(0)).sum::<usize>()).unwrap_or(1)
    } else {
        n - 1
    };
    if body.is_empty() {
        text_label(ui, &head.join("　"), 14.0, WEAK, false);
        return;
    }
    for r in body {
        egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, LINE)).corner_radius(6.0).inner_margin(Margin::symmetric(10, 7)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            let cell = |c: usize| r.get(c).cloned().unwrap_or_default();
            if n == 1 {
                text_label(ui, &cell(0), 14.5, TEXT, false);
            } else if n == 2 {
                text_label(ui, &cell(0), 13.5, TEXT, true);
                text_label(ui, &cell(1), 14.5, TEXT, false);
            } else {
                text_label(ui, &cell(main), 14.5, TEXT, false);
                let mut small = String::new();
                for c in 0..n {
                    if c == main {
                        continue;
                    }
                    if !small.is_empty() {
                        small.push_str("　");
                    }
                    small.push_str(&format!("{}: {}", head.get(c).cloned().unwrap_or_default(), cell(c)));
                }
                text_label(ui, &small, 12.0, WEAK, false);
            }
        });
    }
}


#[cfg(test)]
mod tests {
    use super::{clean_inline, no_end, no_start};

    #[test]
    fn clean_inline_keeps_link_text_and_bold_marks() {
        assert_eq!(clean_inline("[資料](https://example.test) `code` **大事**"), "資料 code **大事**");
        assert_eq!(clean_inline("途中に [かっこ"), "途中に [かっこ");
    }

    #[test]
    fn japanese_line_break_rules_cover_closing_and_opening_marks() {
        assert!(no_start('。'));
        assert!(no_start('っ'));
        assert!(!no_start('あ'));
        assert!(no_end('（'));
        assert!(!no_end('）'));
    }
}
