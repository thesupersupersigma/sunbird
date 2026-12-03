//! `ui.skip-edit-last` and `ui.add-edited-click`, Windows only.
//!
//! The first keeps the up arrow's "edit last message" off the messages plugins
//! pick, the second makes the "(edited)" marker pressable. Both are Windows
//! only, where the locators were checked.
//!
//! The up arrow's query tests each message newest first with one call, which
//! answers false here for a picked message. The marker is a node Discord names
//! `message-edited-{id}` in two places; after either names it, a keyed
//! component joins it drawing a transparent layer over it that takes presses,
//! the way the favorite star joins a video poster, so Discord's own text and
//! tooltip stay.

use std::{
   collections::HashMap,
   ffi::c_void,
   panic,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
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
   MessageGate,
   UiRefusal,
};
use phoenix_sigs::locate::{
   favorite_media::{
      POSTER_ELEMENT_CAP,
      PosterStar,
   },
   message_edit,
};

use crate::{
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
      Scratch,
   },
   modal,
};

/// The editable test, `(message, user) -> bool`, register arguments only.
type TestFn = unsafe extern "C" fn(*const u8, usize, usize, usize) -> bool;
/// The marker naming function and the body's naming call, `(node, ..) ->
/// node`, register arguments only, so a fourth one passed on is never read.
type NameFn = unsafe extern "C" fn(usize, usize, usize, usize) -> usize;
type ComponentFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   usize,
   *mut gpui::RcInner,
   *const RcFnVtbl,
   usize,
) -> *mut u8;
type PushFn = unsafe extern "C" fn(usize, *mut u8) -> usize;

/// The test's original target and where the message id sits past the pointer
/// it gets.
static EDITABLE: OnceLock<(TestFn, usize)> = OnceLock::new();
static NAME: OnceLock<NameFn> = OnceLock::new();
static BODY_NAME: OnceLock<NameFn> = OnceLock::new();
static POSTER: OnceLock<PosterStar> = OnceLock::new();
static SKIPPING: AtomicBool = AtomicBool::new(false);
static CLICKS: AtomicBool = AtomicBool::new(false);

/// Message id to when plugins were asked about its marker and which gate took
/// it. The body names markers on every frame, so plugins are asked again only
/// past [`FRESH`].
static ANSWERS: LazyLock<Mutex<Answers>> = LazyLock::new(Mutex::default);
type Answers = HashMap<u64, (Instant, Option<u64>)>;
const FRESH: Duration = Duration::from_secs(2);
/// About a few screens of edited messages.
const MAX_ANSWERS: usize = 256;

/// `Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>` over the message id.
static LAYER_VTABLE: RcFnVtbl = RcFnVtbl::for_u64(call_layer as *const c_void);
/// The layer's mouse-down listener, the message id riding in its data pointer.
static PRESS_VTABLE: RcFnVtbl = RcFnVtbl::zst(press as *const c_void);
const POSITION_ABSOLUTE: u8 = 1;

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   install_edit_last(image, ix);
   install_marker(image, ix);
}

fn install_edit_last(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("message_edit::edit_last", || message_edit::edit_last(ix))
   {
      Ok(found) => found,
      Err(err) => {
         log::warn!("edit last message: {err}, skip-edit-last stays off");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads, and the locator
   // checked the test is a leaf taking register arguments only, which the
   // detour passes on.
   let orig = unsafe {
      crate::hook_call::<TestFn>(
         image,
         found.site,
         editable as *const () as usize,
         "edit last message test",
      )
   };
   if let Some(orig) = orig {
      let _ = EDITABLE.set((orig, found.message));
      log::info!("edit last message: hooked");
   }
}

fn install_marker(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("message_edit::edited_marker", || {
      message_edit::edited_marker(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("edited marker: {err}, edited clicks stay off");
         return;
      },
   };
   let poster = match crate::located::FAVORITE_MEDIA
      .get(ix)
      .map(|media| media.poster)
   {
      Ok(Some(poster)) => poster,
      Ok(None) => {
         log::warn!("edited marker: no component constructor found, edited clicks stay off");
         return;
      },
      Err(err) => {
         log::warn!("edited marker: {err}, edited clicks stay off");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads, and the locator
   // checked the naming function and the body's call target take register
   // arguments only, which the detours pass on.
   unsafe {
      if let Some(orig) = crate::hook::<NameFn>(
         image,
         found.name,
         name as *const () as usize,
         "edited marker",
      ) {
         let _ = NAME.set(orig);
      }
      if let Some(orig) = crate::hook_call::<NameFn>(
         image,
         found.body_site,
         body_name as *const () as usize,
         "body edited marker",
      ) {
         let _ = BODY_NAME.set(orig);
      }
   }
   let _ = POSTER.set(poster);
   log::info!("edited marker: hooked");
}

pub fn enable(gate: MessageGate, on: bool) -> Result<(), UiRefusal> {
   match gate {
      MessageGate::SkipEditLast => {
         if on && EDITABLE.get().is_none() {
            return Err(UiRefusal::NotFoundInThisBuild);
         }
         SKIPPING.store(on, Ordering::Release);
      },
      MessageGate::EditedClick => {
         let ready = (NAME.get().is_some() || BODY_NAME.get().is_some())
            && POSTER.get().is_some()
            && gpui::located();
         if on && !ready {
            return Err(UiRefusal::NotFoundInThisBuild);
         }
         CLICKS.store(on, Ordering::Release);
         ANSWERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
      },
   }
   Ok(())
}

/// Message `id` as its row last rendered it, or only its id.
fn message_json(id: u64) -> String {
   crate::rows::json(id).map_or_else(|| format!(r#"{{"id":"{id}"}}"#), |json| json.to_string())
}

unsafe extern "C" fn editable(message: *const u8, user: usize, a2: usize, a3: usize) -> bool {
   let &(orig, offset) = EDITABLE
      .get()
      .expect("the detour only runs once EDITABLE is set");
   // SAFETY: forwards the call's arguments to its target.
   let editable = unsafe { orig(message, user, a2, a3) };
   if !editable || !SKIPPING.load(Ordering::Acquire) || message.is_null() {
      return editable;
   }
   // SAFETY: the query passes a live message entry, whose id the locator saw
   // it read `offset` bytes past this pointer.
   let id = unsafe { message.add(offset).cast::<u64>().read_unaligned() };
   // The up arrow asks once per press, newest message first, so plugins are
   // asked on Discord's UI thread like a menu's `action-visible`.
   let skipped = panic::catch_unwind(|| {
      phoenix_runtime::wasm_gated(MessageGate::SkipEditLast, &message_json(id)).is_some()
   })
   .unwrap_or(false);
   !skipped
}

unsafe extern "C" fn name(node: usize, a1: usize, a2: usize, a3: usize) -> usize {
   let orig = *NAME.get().expect("the detour only runs once NAME is set");
   // SAFETY: forwards the call's arguments to its target.
   let node = unsafe { orig(node, a1, a2, a3) };
   pressable(node)
}

unsafe extern "C" fn body_name(node: usize, a1: usize, a2: usize, a3: usize) -> usize {
   let orig = *BODY_NAME
      .get()
      .expect("the detour only runs once BODY_NAME is set");
   // SAFETY: forwards the call's arguments to its target.
   let node = unsafe { orig(node, a1, a2, a3) };
   pressable(node)
}

/// `node`, the named marker of the message the row on this thread renders,
/// with the press layer when a plugin wants it.
fn pressable(node: usize) -> usize {
   if node == 0 || !CLICKS.load(Ordering::Acquire) {
      return node;
   }
   let message = crate::accessories::current_rendering_message_id();
   if message == 0 {
      return node;
   }
   panic::catch_unwind(|| {
      if answer(message).is_some() {
         add_layer(node, message)
      } else {
         node
      }
   })
   .unwrap_or(node)
}

/// The gate that takes presses on message `id`'s marker, asking plugins only
/// past [`FRESH`].
fn answer(id: u64) -> Option<u64> {
   if let Some(&(at, gate)) = ANSWERS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(&id)
      && at.elapsed() < FRESH
   {
      return gate;
   }
   let gate = phoenix_runtime::wasm_gated(MessageGate::EditedClick, &message_json(id));
   let mut answers = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
   if answers.len() >= MAX_ANSWERS {
      answers.retain(|_, (at, _)| at.elapsed() < FRESH);
      if answers.len() >= MAX_ANSWERS {
         answers.clear();
      }
   }
   answers.insert(id, (Instant::now(), gate));
   gate
}

fn add_layer(node: usize, message: u64) -> usize {
   let Some(poster) = POSTER.get() else {
      return node;
   };
   let Some(rc) = gpui::alloc_rc_u64(message) else {
      return node;
   };
   let key = format!("sunbird-edited-{message}");
   let mut element = Scratch::<POSTER_ELEMENT_CAP>::zeroed();
   // SAFETY: the favorite media locator checked these: the component takes
   // the Rc and a fresh node, and the push moves the `element_size`-byte
   // component into the marker node, which the caller hands on as before.
   unsafe {
      let fallback =
         std::mem::transmute::<usize, unsafe extern "C" fn() -> usize>(poster.node_new)();
      std::mem::transmute::<usize, ComponentFn>(poster.component)(
         element.as_mut_ptr(),
         key.as_ptr(),
         key.len(),
         rc,
         &raw const LAYER_VTABLE,
         fallback,
      );
      std::mem::transmute::<usize, PushFn>(poster.push)(node, element.as_mut_ptr())
   }
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement`: a transparent
/// layer over the whole marker that listens for presses.
unsafe extern "C" fn call_layer(
   out: *mut RawAnyElement,
   data: *const u64,
   _window: usize,
   _app: usize,
) -> *mut RawAnyElement {
   // SAFETY: the Rc holds the message id until its drop.
   let message = unsafe { data.read() };
   let element = panic::catch_unwind(|| layer(message))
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

fn layer(message: u64) -> Option<RawAnyElement> {
   let mut layer = gpui::raw_div()?;
   gpui::style_div(&mut layer, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui::gpui_px(0.0));
   });
   gpui::pointing(&mut layer);
   modal::listen_mouse_down(&mut layer, message as *mut u8, &PRESS_VTABLE);
   gpui::div_any(layer)
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`. The
/// message id rides in the data pointer.
unsafe fn press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase != modal::PHASE_BUBBLE || !modal::hovered(hitbox, window) {
         return;
      }
      // SAFETY: GPUI passes the live `MouseDownEvent`.
      let button = unsafe { event.add(crate::double_click::BUTTON).read() };
      if button == crate::double_click::LEFT {
         let _ = worker().send(data as u64);
      }
   });
}

fn worker() -> &'static mpsc::Sender<u64> {
   static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-edited".to_owned())
         .spawn(move || {
            while let Ok(message) = rx.recv() {
               let gate = ANSWERS
                  .lock()
                  .unwrap_or_else(PoisonError::into_inner)
                  .get(&message)
                  .and_then(|&(_, gate)| gate);
               if let Some(gate) = gate {
                  phoenix_runtime::wasm_gate_press(gate, &message_json(message));
               }
            }
         });
      tx
   })
}
