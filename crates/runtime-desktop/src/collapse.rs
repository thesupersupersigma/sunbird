//! Folded message runs for the `collapse-messages` decoration. A run's first
//! row draws a summary that opens or folds the run on click, and the rows of a
//! folded run lay out at no size. Plugins name the runs, since rendered rows
//! are virtualized and cannot tell which messages sit next to each other.

use std::{
   collections::HashSet,
   ffi::c_void,
   ptr,
   sync::{
      LazyLock,
      Mutex,
      PoisonError,
   },
};

use phoenix_runtime::{
   Decoration,
   Rendered,
};

use crate::{
   cache::BoundedCache,
   gpui::{
      self,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
      argb_to_hsla,
      gpui_px,
   },
};

/// One message's place in a run, from a `collapse-messages` decorator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fold {
   /// The run's first message, which draws the summary.
   pub run:    u64,
   /// The summary while folded and while open, on the first message only.
   pub folded: String,
   pub open:   String,
   pub color:  Option<u32>,
}

impl Fold {
   /// What a decorator drew for `message`: the run's id, then on its first
   /// message the folded and open summaries. `None` when the run's id doesn't
   /// parse, or the first message has no summary, since a folded run without
   /// one could never be opened.
   pub fn of(rendered: &Rendered, message: u64) -> Option<Self> {
      let mut pieces = rendered.pieces.iter();
      let run = pieces
         .next()?
         .text
         .trim()
         .parse::<u64>()
         .ok()
         .filter(|&run| run != 0)?;
      let folded = pieces.next().filter(|piece| !piece.text.is_empty());
      if run == message && folded.is_none() {
         return None;
      }
      let open = pieces
         .next()
         .filter(|piece| !piece.text.is_empty())
         .or(folded);
      Some(Self {
         run,
         folded: folded.map_or_default(|piece| piece.text.clone()),
         open: open.map_or_default(|piece| piece.text.clone()),
         color: folded.and_then(|piece| piece.color),
      })
   }
}

/// Each message's last known fold, by id. Kept apart from the accessories
/// cache, which a plugin's `invalidate` clears, so a folded row stays folded
/// while it is asked again instead of opening for a frame.
static FOLDS: LazyLock<Mutex<BoundedCache<Fold>>> =
   LazyLock::new(|| Mutex::new(BoundedCache::new(8192)));

/// Notes what a decorator drew for `message`, returning whether it changed.
pub fn remember(message: u64, fold: Option<Fold>) -> bool {
   let mut folds = FOLDS.lock().unwrap_or_else(PoisonError::into_inner);
   if folds.get(message) == fold.as_ref() {
      return false;
   }
   match fold {
      Some(fold) => {
         folds.insert(message, fold);
      },
      None => folds.remove(message),
   }
   true
}

/// Runs the user opened, by first message. Only clicks add to it, so it stays
/// small.
static OPEN: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);

fn is_open(run: u64) -> bool {
   OPEN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .contains(&run)
}

/// Opens a folded run or folds an open one.
fn toggle(run: u64) {
   let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
   if !open.remove(&run) {
      open.insert(run);
   }
}

/// Folds the row `sret` holds for `message` by its fold: the run's first row
/// gets the summary above it, and every row of a folded run is hidden.
pub fn apply(sret: *mut RawAnyElement, message: u64) {
   if !phoenix_runtime::wasm_decorates(Decoration::CollapseMessages) {
      return;
   }
   let Some(fold) = FOLDS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(message)
      .cloned()
   else {
      return;
   };
   let open = is_open(fold.run);
   if message != fold.run {
      if !open {
         // SAFETY: `sret` holds the rendered row and gets it back, hidden.
         unsafe { ptr::write(sret, crate::views::hide(ptr::read(sret))) };
      }
      return;
   }
   let (Some(stack), Some(summary)) = (gpui::v_stack(0.0), summary(&fold, open)) else {
      return;
   };
   let mut stack = gpui::push_div(stack, summary);
   // SAFETY: `sret` holds the rendered row, and gets it back or the stack.
   let row = unsafe { ptr::read(sret) };
   let mut row = if open { row } else { crate::views::hide(row) };
   if !gpui::push_any(&mut stack, &mut row) {
      // SAFETY: the row was not moved into the stack.
      unsafe { ptr::write(sret, row) };
      return;
   }
   gpui::write_any(stack, sret);
}

/// The run's summary line under the content column, opening or folding the
/// run when pressed.
fn summary(fold: &Fold, open: bool) -> Option<RawDiv> {
   let color = fold.color.map_or_else(
      || crate::mana_theme::color_to_hsla(crate::mana_theme::sunbird_palette().text_muted, None),
      argb_to_hsla,
   );
   let mut line = gpui::raw_div()?;
   gpui::style_div(&mut line, |s| {
      let [top, right, bottom, left] = s.at.padding;
      s.length(s.at.font_size, gpui_px(14.0));
      s.length(s.at.line_height, gpui_px(18.0));
      s.hsla(s.at.text_color, color);
      s.lengths(&[top, bottom], gpui_px(4.0));
      s.length(right, gpui_px(16.0));
      // Discord's content column, where accessories start too.
      s.length(left, gpui_px(72.0));
   });
   gpui::pointing(&mut line);
   let mut text = gpui::str_to_any(if open { &fold.open } else { &fold.folded })?;
   // The run id rides in the zero-sized listener's data pointer, never read.
   (gpui::push_any(&mut line, &mut text)
      && crate::modal::listen_mouse_down(&mut line, fold.run as *mut u8, &PRESS_VTBL))
   .then_some(line)
}

static PRESS_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     press as *const c_void,
   call_mut:      press as *const c_void,
   call:          press as *const c_void,
   extra:         ptr::null(),
};

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn press(
   data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == crate::modal::PHASE_BUBBLE && crate::modal::hovered(hitbox, window) {
         toggle(data as u64);
         crate::accessories::invalidate_discord_windows();
      }
   });
}

#[cfg(test)]
mod tests {
   use phoenix_runtime::{
      Piece,
      PieceStyle,
   };

   use super::*;

   fn drawn(texts: &[&str]) -> Rendered {
      Rendered {
         priority:   0,
         pieces:     texts
            .iter()
            .map(|text| {
               Piece {
                  text:       (*text).to_owned(),
                  color:      Some(0xFFFF_0000),
                  icons:      Vec::new(),
                  background: None,
                  style:      PieceStyle::default(),
               }
            })
            .collect(),
         tint:       None,
         styled:     false,
         text_color: None,
         background: None,
      }
   }

   #[test]
   fn first_message_needs_a_summary() {
      assert_eq!(Fold::of(&drawn(&["7"]), 7), None);
      let fold = Fold::of(&drawn(&["7", "2 deleted", "hide"]), 7).unwrap();
      assert_eq!(
         (fold.run, fold.folded.as_str(), fold.open.as_str()),
         (7, "2 deleted", "hide")
      );
      assert_eq!(fold.color, Some(0xFFFF_0000));
      assert_eq!(
         Fold::of(&drawn(&["7", "2 deleted"]), 7).unwrap().open,
         "2 deleted"
      );
   }

   #[test]
   fn later_messages_name_only_the_run() {
      let fold = Fold::of(&drawn(&[" 7 "]), 9).unwrap();
      assert_eq!(fold.run, 7);
      assert_eq!(fold.folded, "");
      assert_eq!(Fold::of(&drawn(&["x"]), 9), None);
      assert_eq!(Fold::of(&drawn(&["0"]), 9), None);
      assert_eq!(Fold::of(&drawn(&[]), 9), None);
   }

   #[test]
   fn remember_reports_changes() {
      let fold = Fold::of(&drawn(&["5"]), 6);
      assert!(remember(6, fold.clone()));
      assert!(!remember(6, fold));
      assert!(remember(6, None));
      assert!(!remember(6, None));
   }

   #[test]
   fn toggle_opens_and_folds() {
      assert!(!is_open(41));
      toggle(41);
      assert!(is_open(41));
      toggle(41);
      assert!(!is_open(41));
   }
}
