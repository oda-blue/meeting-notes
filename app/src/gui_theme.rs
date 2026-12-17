//! Shared palette for the meeting window.

use eframe::egui::Color32;

pub(crate) const BG: Color32 = Color32::from_rgb(0xF6, 0xF4, 0xEE);
pub(crate) const SURFACE: Color32 = Color32::WHITE;
pub(crate) const TEXT: Color32 = Color32::from_rgb(0x22, 0x26, 0x2B);
pub(crate) const WEAK: Color32 = Color32::from_rgb(0x66, 0x6B, 0x73);
pub(crate) const LINE: Color32 = Color32::from_rgb(0xDA, 0xD6, 0xCB);
pub(crate) const ME: Color32 = Color32::from_rgb(0x2B, 0x6C, 0xB0);
pub(crate) const OT_BAR: Color32 = Color32::from_rgb(0xC9, 0x70, 0x2E);
pub(crate) const OT_NAME: Color32 = Color32::from_rgb(0xA8, 0x48, 0x0F);
pub(crate) const WARN_TXT: Color32 = Color32::from_rgb(0x6B, 0x34, 0x00);
pub(crate) const WARN_BG: Color32 = Color32::from_rgb(0xFF, 0xF1, 0xD6);
pub(crate) const WARN_BORDER: Color32 = Color32::from_rgb(0xE0, 0xA0, 0x30);
pub(crate) const REC: Color32 = Color32::from_rgb(0xC4, 0x26, 0x1C);
pub(crate) const ACTION: Color32 = Color32::from_rgb(0x1F, 0x5F, 0xA8);
pub(crate) const OK_DOT: Color32 = Color32::from_rgb(0x2E, 0x9D, 0x5B);
pub(crate) const DISABLED_BG: Color32 = Color32::from_rgb(0xE4, 0xE1, 0xD8);
pub(crate) const DISABLED_FG: Color32 = Color32::from_rgb(0x6B, 0x6F, 0x76);
/// Selected engine card on the settings page (pale blue under the ACTION outline).
pub(crate) const SEL_BG: Color32 = Color32::from_rgb(0xEE, 0xF4, 0xFB);
/// Ghost example text inside an empty input field.
pub(crate) const GHOST: Color32 = Color32::from_rgb(0xA4, 0xA9, 0xB0);
/// The pale notice box under a settings section (API-key note).
pub(crate) const NOTICE_BG: Color32 = Color32::from_rgb(0xF1, 0xEF, 0xE8);
