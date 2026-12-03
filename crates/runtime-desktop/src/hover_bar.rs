//! Plugin buttons in the message hover bar (`ui.add-hover-action`), ahead of
//! Discord's own, and `ui.hide-hover-buttons`, which leaves Discord's buttons
//! and quick reactions out of a message's bar. Windows only, where the
//! locator was checked.
//!
//! The render's props hold one byte per Discord button saying whether it
//! shows, which a hidden bar clears for the call and puts back after. The
//! lists ahead of the buttons are skipped at their calls, and plugin buttons
//! go in at the call adding Discord's first button, as one keyed component
//! drawing GPUI icon buttons, the way the favorite star joins a video poster.

use std::{
   cell::RefCell,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      Arc,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   Hover,
   UiRefusal,
};
use phoenix_sigs::locate::{
   favorite_media::{
      POSTER_ELEMENT_CAP,
      PosterStar,
   },
   hover_bar::{
      self,
      HoverBar,
      MAX_LISTS,
   },
};

use crate::{
   composer::buttons::{
      Button,
      icon_button,
      push_cell,
   },
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
      Scratch,
   },
   modal,
};

/// The render, `(props, theme, flag) -> bar`, and each part's call, `(bar,
/// ..) -> bar`. All take register arguments only, so a fourth one passed on
/// is never read.
type PartFn = unsafe extern "C" fn(usize, usize, usize, usize) -> usize;
type ComponentFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   usize,
   *mut gpui::RcInner,
   *const RcFnVtbl,
   usize,
) -> *mut u8;
type PushFn = unsafe extern "C" fn(usize, *mut u8) -> usize;

static FOUND: OnceLock<HoverBar> = OnceLock::new();
static POSTER: OnceLock<PosterStar> = OnceLock::new();
static RENDER: OnceLock<PartFn> = OnceLock::new();
static FIRST_BUTTON: OnceLock<PartFn> = OnceLock::new();
static LISTS: [OnceLock<PartFn>; MAX_LISTS] = [const { OnceLock::new() }; MAX_LISTS];
const LIST_DETOURS: [PartFn; MAX_LISTS] = [list::<0>, list::<1>, list::<2>, list::<3>];
static ENABLED: AtomicBool = AtomicBool::new(false);

/// What the plugins answered for the message whose bar was drawn last. The
/// bar redraws every frame while hovered, so they are asked again only past
/// [`FRESH`].
static ANSWER: Mutex<Option<(u64, Instant, Arc<Hover>)>> = Mutex::new(None);
const FRESH: Duration = Duration::from_millis(500);
/// The message whose plugin buttons were drawn last, which a press acts on.
static SHOWN: AtomicU64 = AtomicU64::new(0);

/// A Discord hover bar button is a 2rem box around a 1.25rem icon.
const PAD_REMS: f32 = 0.375;

thread_local! {
   /// The message and answer of the bar the render on this thread is drawing.
   static DRAWING: RefCell<Option<(u64, Arc<Hover>)>> = const { RefCell::new(None) };
}

/// `Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>`'s vtable for [`Drawn`].
static DRAWN_VTABLE: RcFnVtbl = RcFnVtbl {
   drop_in_place: drop_drawn as *const c_void,
   ..RcFnVtbl::for_u64(call_drawn as *const c_void)
};
static PRESS_VTABLE: RcFnVtbl = RcFnVtbl::zst(press as *const c_void);

/// The plugin buttons one bar draws.
struct Drawn {
   message: u64,
   buttons: Vec<Button>,
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("hover_bar::hover_bar", || hover_bar::hover_bar(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("hover bar: {err}, plugin hover buttons stay off");
         return;
      },
   };
   let poster = match crate::located::FAVORITE_MEDIA
      .get(ix)
      .map(|media| media.poster)
   {
      Ok(Some(poster)) => poster,
      Ok(None) => {
         log::warn!("hover bar: no component constructor found, plugin hover buttons stay off");
         return;
      },
      Err(err) => {
         log::warn!("hover bar: {err}, plugin hover buttons stay off");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads, and the locator
   // checked the render and every hooked call take register arguments only,
   // which the detours pass on.
   unsafe {
      let Some(render) = crate::hook::<PartFn>(
         image,
         found.render,
         render as *const () as usize,
         "hover bar render",
      ) else {
         return;
      };
      let _ = RENDER.set(render);
      if let Some(first) = crate::hook_call::<PartFn>(
         image,
         found.first_button,
         first_button as *const () as usize,
         "hover bar first button",
      ) {
         let _ = FIRST_BUTTON.set(first);
      }
      for ((&site, slot), detour) in found.lists.iter().zip(&LISTS).zip(LIST_DETOURS) {
         if let Some(orig) =
            crate::hook_call::<PartFn>(image, site, detour as *const () as usize, "hover bar list")
         {
            let _ = slot.set(orig);
         }
      }
   }
   let _ = POSTER.set(poster);
   let _ = FOUND.set(found);
   log::info!("hover bar: hooked");
}

fn ready() -> bool {
   RENDER.get().is_some() && FIRST_BUTTON.get().is_some() && POSTER.get().is_some()
}

/// Whether plugins have a part in hover bars.
pub fn active() -> bool {
   ENABLED.load(Ordering::Acquire)
}

pub fn enable(on: bool) -> Result<(), UiRefusal> {
   if on && !(ready() && gpui::located()) {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   ENABLED.store(on, Ordering::Release);
   forget();
   Ok(())
}

fn forget() {
   *ANSWER.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Message `id` as its row last rendered it, or only its id.
fn message_json(id: u64) -> String {
   crate::rows::json(id).map_or_else(|| format!(r#"{{"id":"{id}"}}"#), |json| json.to_string())
}

/// What the plugins put in message `id`'s bar, asking them only past
/// [`FRESH`]. They answer on Discord's UI thread, like a menu's
/// `action-visible`.
fn answer(id: u64) -> Arc<Hover> {
   if let Some((held, at, hover)) = &*ANSWER.lock().unwrap_or_else(PoisonError::into_inner)
      && *held == id
      && at.elapsed() < FRESH
   {
      return Arc::clone(hover);
   }
   let hover = Arc::new(phoenix_runtime::wasm_hover(&message_json(id)));
   *ANSWER.lock().unwrap_or_else(PoisonError::into_inner) =
      Some((id, Instant::now(), Arc::clone(&hover)));
   hover
}

fn hiding() -> bool {
   DRAWING.with_borrow(|drawing| drawing.as_ref().is_some_and(|(_, hover)| hover.hide))
}

unsafe extern "C" fn render(props: usize, theme: usize, flag: usize, a3: usize) -> usize {
   let orig = *RENDER
      .get()
      .expect("the detour only runs once RENDER is set");
   let message = crate::accessories::current_rendering_message_id();
   if !active() || message == 0 || props == 0 {
      // SAFETY: forwards the render's arguments.
      return unsafe { orig(props, theme, flag, a3) };
   }
   let Ok(hover) = panic::catch_unwind(|| answer(message)) else {
      // SAFETY: as above.
      return unsafe { orig(props, theme, flag, a3) };
   };
   let hides = match (hover.hide, FOUND.get()) {
      (true, Some(found)) => found.hides.as_slice(),
      _ => &[],
   };
   let props = props as *mut u8;
   // SAFETY: `props` is the body's live props, which it drops after the call,
   // and the locator read each hidden byte off it in the render.
   let saved = hides
      .iter()
      .map(|hide| unsafe { props.add(hide.offset).replace(hide.value) })
      .collect::<Vec<_>>();
   DRAWING.set(Some((message, hover)));
   // SAFETY: forwards the render's arguments.
   let bar = unsafe { orig(props as usize, theme, flag, a3) };
   DRAWING.set(None);
   for (hide, old) in hides.iter().zip(saved) {
      // SAFETY: puts back the bytes cleared above.
      unsafe { props.add(hide.offset).write(old) };
   }
   bar
}

/// A list ahead of the buttons, skipped on a hidden bar. Each borrows what it
/// draws, so a skipped call leaves nothing to drop.
unsafe extern "C" fn list<const N: usize>(bar: usize, a1: usize, a2: usize, a3: usize) -> usize {
   if hiding() {
      return bar;
   }
   // SAFETY: forwards the call's arguments to its target.
   LISTS[N]
      .get()
      .map_or(bar, |orig| unsafe { orig(bar, a1, a2, a3) })
}

/// Discord's first button, after which its own buttons follow, so plugin
/// buttons go in first.
unsafe extern "C" fn first_button(bar: usize, a1: usize, a2: usize, a3: usize) -> usize {
   let orig = *FIRST_BUTTON
      .get()
      .expect("the detour only runs once FIRST_BUTTON is set");
   let bar = panic::catch_unwind(|| add_buttons(bar)).unwrap_or(bar);
   // SAFETY: forwards the call's arguments to its target.
   unsafe { orig(bar, a1, a2, a3) }
}

fn add_buttons(bar: usize) -> usize {
   let Some((message, hover)) = DRAWING.with_borrow(Clone::clone) else {
      return bar;
   };
   let Some(poster) = POSTER.get() else {
      return bar;
   };
   if hover.buttons.is_empty() {
      return bar;
   }
   let buttons = hover
      .buttons
      .iter()
      .map(|action| {
         Button {
            id:    action.id,
            label: action.row.label.clone(),
            tint:  None,
            icon:  action.row.icon.as_ref().and_then(crate::icons::path),
         }
      })
      .collect();
   let drawn = Box::into_raw(Box::new(Drawn { message, buttons }));
   // Discord frees the `Rc` and drops the buttons through `DRAWN_VTABLE`.
   let Some(rc) = gpui::alloc_rc_u64(drawn as u64) else {
      // SAFETY: nothing took the Box leaked above.
      drop(unsafe { Box::from_raw(drawn) });
      return bar;
   };
   let key = format!("sunbird-hover-{message}");
   let mut element = Scratch::<POSTER_ELEMENT_CAP>::zeroed();
   // SAFETY: the favorite media locator checked these: the component takes
   // the Rc and a fresh node, and the push moves the `element_size`-byte
   // component into the bar, the node the render threads through its parts.
   unsafe {
      let fallback =
         std::mem::transmute::<usize, unsafe extern "C" fn() -> usize>(poster.node_new)();
      std::mem::transmute::<usize, ComponentFn>(poster.component)(
         element.as_mut_ptr(),
         key.as_ptr(),
         key.len(),
         rc,
         &raw const DRAWN_VTABLE,
         fallback,
      );
      std::mem::transmute::<usize, PushFn>(poster.push)(bar, element.as_mut_ptr())
   }
}

unsafe extern "C" fn drop_drawn(data: *mut *mut Drawn) {
   // SAFETY: Discord drops the value once, the Box `add_buttons` leaked.
   drop(unsafe { Box::from_raw(data.read()) });
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement`.
unsafe extern "C" fn call_drawn(
   out: *mut RawAnyElement,
   data: *const *mut Drawn,
   _window: usize,
   _app: usize,
) -> *mut RawAnyElement {
   // SAFETY: the Rc holds the live Drawn until its drop.
   let drawn = unsafe { &*data.read() };
   SHOWN.store(drawn.message, Ordering::Release);
   let element = panic::catch_unwind(AssertUnwindSafe(|| row(drawn)))
      .ok()
      .flatten()
      .or_else(|| gpui::div_any(gpui::raw_div()?));
   // Discord needs an element back.
   if let Some(element) = element {
      // SAFETY: `out` is Discord's AnyElement return slot.
      unsafe { out.write(element) };
   }
   out
}

fn row(drawn: &Drawn) -> Option<RawAnyElement> {
   let hovered =
      crate::mana_theme::color_to_hsla(crate::mana_theme::sunbird_palette().border, None);
   let mut row = gpui::h_row(0.0, false)?;
   for button in &drawn.buttons {
      let Some(mut cell) = icon_button(button, PAD_REMS, &PRESS_VTABLE) else {
         continue;
      };
      gpui::hover_background(&mut cell, &format!("sunbird-hover-{}", button.id), hovered);
      row = push_cell(row, cell, button, "sunbird-hover");
   }
   gpui::div_any(row)
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`. The
/// action's id rides in the data pointer.
unsafe fn press(
   data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE && modal::hovered(hitbox, window) {
         let _ = worker().send((data as u64, SHOWN.load(Ordering::Acquire)));
      }
   });
}

fn worker() -> &'static mpsc::Sender<(u64, u64)> {
   static WORKER: OnceLock<mpsc::Sender<(u64, u64)>> = OnceLock::new();
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, u64)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-hover".to_owned())
         .spawn(move || {
            while let Ok((action, message)) = rx.recv() {
               phoenix_runtime::wasm_action_press(action, None, &message_json(message));
               // What the press changed shows on the next bar drawn.
               forget();
            }
         });
      tx
   })
}
