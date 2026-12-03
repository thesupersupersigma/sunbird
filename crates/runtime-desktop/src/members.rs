//! Plugin decorations keyed by user id for Desktop Phoenix: the member list
//! and DM list (`phoenix.ui.addMemberDecoration`) and message headers
//! (`phoenix.ui.addMessageHeaderDecoration`, drawn by [`crate::headers`]).
//!
//! In the member list's row renderer, the function formatting `member-{}-{}`
//! found by [`rows::member_row`], the calls adding the member's name to its
//! row are pointed at a detour that adds plugin decorations right after it.

use std::{
   ffi::c_void,
   sync::{
      LazyLock,
      OnceLock,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::Decoration;
use phoenix_sigs::locate::{
   Frame,
   rows::{
      self,
      DmRow,
      MemberName,
      MemberRow,
      Recipient,
   },
};

use crate::{
   accessories::{
      RenderedAccessory,
      invalidate_discord_windows,
      render_now,
   },
   cache::{
      BoundedCache,
      batch,
   },
   gpui,
};

/// `Div::child` by value, as the name row adds the name: `(sret, div, &name)`.
type NameChildFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;

#[derive(PartialEq, Eq)]
enum CacheEntry {
   Pending,
   /// What JS plugins drew, shown while the worker asks wasm decorators.
   Partial(Vec<RenderedAccessory>),
   Ready(Vec<RenderedAccessory>),
}

const MAX_CACHE_ENTRIES: usize = 8192;
/// Snowflakes from 2015 on are far above this, so anything below is not an id.
pub const MIN_SNOWFLAKE: u64 = 1 << 40;

/// Where decorations keyed by user id go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
   /// After names in the member list.
   Members,
   /// After authors' names in message headers.
   Headers,
   /// Before channel names in the channel list, keyed by channel id.
   Channels,
}

impl Place {
   /// The wasm decorations drawn here, and whether each goes at the row's end.
   const fn wasm(self) -> &'static [(Decoration, bool)] {
      match self {
         Self::Members => &[(Decoration::MemberName, false)],
         Self::Headers => &[(Decoration::AuthorName, false)],
         Self::Channels => &[(Decoration::ChannelStart, false), (Decoration::ChannelEnd, true)],
      }
   }

   /// The place wasm decorations at `decoration` draw in.
   pub const fn of(decoration: Decoration) -> Option<Self> {
      match decoration {
         Decoration::MemberName => Some(Self::Members),
         Decoration::AuthorName => Some(Self::Headers),
         Decoration::ChannelStart | Decoration::ChannelEnd => Some(Self::Channels),
         Decoration::MessageContent
         | Decoration::MessageHeader
         | Decoration::ServerTooltip
         | Decoration::ProfileSection
         | Decoration::GrayscaleMedia
         | Decoration::GrayscaleAttachments
         | Decoration::CollapseMessages => None,
      }
   }

   pub const fn decorations(self) -> &'static Decorations {
      match self {
         Self::Members => &MEMBERS,
         Self::Headers => &HEADERS,
         Self::Channels => &CHANNELS,
      }
   }
}

/// What a [`Place`]'s decorations drew per user, filled on a worker thread so
/// Discord's render never waits on plugins.
pub struct Decorations {
   place:  Place,
   active: AtomicUsize,
   cache:  LazyLock<RwLock<BoundedCache<CacheEntry>>>,
   worker: OnceLock<mpsc::Sender<u64>>,
   /// Whether renders took too long to run inline.
   slow:   AtomicBool,
}

pub static MEMBERS: Decorations = Decorations::new(Place::Members);
pub static HEADERS: Decorations = Decorations::new(Place::Headers);
pub static CHANNELS: Decorations = Decorations::new(Place::Channels);

impl Decorations {
   const fn new(place: Place) -> Self {
      Self {
         place,
         active: AtomicUsize::new(0),
         cache: LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES))),
         worker: OnceLock::new(),
         slow: AtomicBool::new(false),
      }
   }

   pub fn active(&self) -> bool {
      self.active.load(Ordering::Relaxed) > 0 || self.wasm_active()
   }

   fn wasm_active(&self) -> bool {
      self
         .place
         .wasm()
         .iter()
         .any(|&(decoration, _)| phoenix_runtime::wasm_decorates(decoration))
   }

   /// Forgets what was drawn for `id`, or for every item, so wasm decorators
   /// are asked again.
   pub fn redecorate(&'static self, id: Option<u64>) {
      if self.active() {
         self.ensure_worker();
      }
      if let Ok(mut map) = self.cache.write() {
         match id {
            Some(id) => map.remove(id),
            None => map.clear(),
         }
      }
      self.redraw();
   }

   pub fn set_active_count(&'static self, count: usize) {
      self.active.store(count, Ordering::Release);
      if count > 0 {
         self.ensure_worker();
      }
   }

   pub fn clear_cache(&self) {
      self.slow.store(false, Ordering::Relaxed);
      if let Ok(mut map) = self.cache.write() {
         map.clear();
      }
   }

   /// Stores what the decorations drew for `user_id` (a channel id for
   /// [`Place::Channels`]) and repaints when it changed.
   pub fn set_rendered(&'static self, user_id: u64, items: Vec<RenderedAccessory>) {
      if self.store_js(user_id, items) {
         self.redraw();
      }
   }

   /// Caches what JS plugins drew for `user_id`, as `Partial` for the worker
   /// to add wasm decorations to while any are active. Tells whether the
   /// entry changed.
   fn store_js(&'static self, user_id: u64, mut items: Vec<RenderedAccessory>) -> bool {
      items.sort_by_key(|a| a.priority);
      let wasm_after = self.wasm_active();
      let entry = if wasm_after {
         CacheEntry::Partial(items)
      } else {
         CacheEntry::Ready(items)
      };
      let changed = self.cache.write().is_ok_and(|mut map| {
         let same = map.get(user_id) == Some(&entry);
         map.insert(user_id, entry);
         !same
      });
      if wasm_after {
         let _ = self.ensure_worker().send(user_id);
      }
      changed
   }

   /// Repaints for a change, which for channels can wait on the frames the
   /// channel list draws anyway.
   fn redraw(&self) {
      if matches!(self.place, Place::Channels) {
         crate::channels::redraw_soon();
      } else {
         invalidate_discord_windows();
      }
   }

   fn ensure_worker(&'static self) -> &'static mpsc::Sender<u64> {
      self.worker.get_or_init(|| {
         let (tx, rx) = mpsc::channel::<u64>();
         let name = match self.place {
            Place::Members => "sunbird-members",
            Place::Headers => "sunbird-headers",
            Place::Channels => "sunbird-channels",
         };
         let _ = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
               while let Ok(id) = rx.recv() {
                  let mut any_drawn = false;
                  for uid in batch(id, &rx) {
                     if !self.active() {
                        break;
                     }
                     let Some((revision, partial)) = self.cache.read().ok().and_then(|map| {
                        let partial = match map.get(uid)? {
                           CacheEntry::Pending => false,
                           CacheEntry::Partial(_) => true,
                           CacheEntry::Ready(_) => return None,
                        };
                        Some((map.revision(uid)?, partial))
                     }) else {
                        continue;
                     };
                     let mut items = if partial {
                        Vec::new()
                     } else {
                        phoenix_runtime::engine().map_or_default(|engine| {
                           crate::js::ui::render_decorations(&engine, self.place, uid)
                        })
                     };
                     for &(decoration, end) in self.place.wasm() {
                        items.extend(
                           phoenix_runtime::wasm_decorate(decoration, uid)
                              .into_iter()
                              .map(|rendered| RenderedAccessory::from_wasm(&rendered, end)),
                        );
                     }
                     let drawn = !items.is_empty();
                     let published = self.cache.write().is_ok_and(|mut map| {
                        let mut items = match map.get(uid) {
                           Some(CacheEntry::Partial(js)) => {
                              js.iter().cloned().chain(items).collect()
                           },
                           _ => items,
                        };
                        items.sort_by_key(|a| a.priority);
                        map.replace_at(uid, revision, CacheEntry::Ready(items))
                           .is_some()
                     });
                     any_drawn |= published && drawn;
                  }
                  if any_drawn {
                     self.redraw();
                  }
               }
            });
         tx
      })
   }

   /// What the decorations drew for `user_id`, queueing them when unknown.
   pub fn lookup(&'static self, user_id: u64) -> Option<Vec<RenderedAccessory>> {
      if let Ok(map) = self.cache.read()
         && let Some(entry) = map.get(user_id)
      {
         return match entry {
            CacheEntry::Ready(items) | CacheEntry::Partial(items) if !items.is_empty() => {
               Some(items.clone())
            },
            _ => None,
         };
      }
      let queue = self.cache.write().is_ok_and(|mut map| {
         if map.contains_key(user_id) {
            return false;
         }
         map.insert(user_id, CacheEntry::Pending);
         true
      });
      if !queue {
         return None;
      }
      let Some(mut items) = render_now(&self.slow, |engine| {
         crate::js::ui::render_decorations(engine, self.place, user_id)
      }) else {
         let _ = self.ensure_worker().send(user_id);
         return None;
      };
      items.sort_by_key(|a| a.priority);
      self.store_js(user_id, items.clone());
      (!items.is_empty()).then_some(items)
   }
}

static ORIG_NAME_CHILD: OnceLock<NameChildFn> = OnceLock::new();
/// Where the name detour finds the closure's environment: `[frame+slot]`, or
/// the frame itself with [`ENV_IS_FRAME`].
static CLOSURE_SLOT: AtomicUsize = AtomicUsize::new(ENV_IS_FRAME);
const ENV_IS_FRAME: usize = usize::MAX;
static ENV_USER_ID: AtomicUsize = AtomicUsize::new(0);

/// Locates the member row and hooks the calls adding its name, from
/// `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop members: GPUI text/push primitives unavailable, skipping");
      return;
   }
   // Without it, decorations show their text instead of icons.
   gpui::locate_svg(ix);
   let member = crate::located::get("rows::member_row", || rows::member_row(ix));
   let dm = crate::located::DM_ROW.get(ix);
   match member {
      Ok(MemberRow {
         env,
         name:
            MemberName::Calls {
               sites,
               frame,
               closure_slot,
            },
         ..
      }) => install_name(image, &sites, frame, closure_slot, env),
      #[cfg(arm64_desktop)]
      Ok(MemberRow {
         env,
         name: MemberName::Closure(closure),
         ..
      }) => arm64::install_member(image, closure, env),
      #[cfg(not(arm64_desktop))]
      Ok(_) => log::warn!("desktop members: the member row hooks no name calls, skipping"),
      Err(err) => log::warn!("desktop members: {err}, skipping"),
   }
   match dm {
      Ok(DmRow {
         site,
         some,
         user,
         recipient: Recipient::Frame(frame),
         ..
      }) => install_dm(image, site, frame, some, user),
      #[cfg(arm64_desktop)]
      Ok(
         row @ DmRow {
            recipient: Recipient::Props { child },
            ..
         },
      ) => arm64::install_dm(image, &row, child),
      #[cfg(not(arm64_desktop))]
      Ok(_) => log::warn!("desktop members: the DM row hooks no name call, skipping the DM list"),
      Err(err) => log::warn!("desktop members: {err}, skipping the DM list"),
   }
}

/// The callee of the call at `site`, before it is hooked: `call rel32`, or
/// through a pointer slot in ELF builds.
fn callee_at(image: &Image<'_>, site: usize) -> Option<usize> {
   let code = image.read(site, 6).or_else(|| image.read(site, 5))?;
   phoenix_hook::x86::call_target(image, code, site).map(|(_, callee)| callee)
}

static ORIG_DM_CHILD: OnceLock<NameChildFn> = OnceLock::new();
static DM_SOME: AtomicUsize = AtomicUsize::new(0);
static DM_USER: AtomicUsize = AtomicUsize::new(0);

/// Points the call adding the recipient's name to a DM row at
/// [`dm_child_detour`], so member decorations follow the name there too, as
/// Vencord's member list setting covers the DM list.
fn install_dm(image: &Image<'static>, site: usize, frame: Frame, some: usize, user: usize) {
   let Some(target) = callee_at(image, site) else {
      return;
   };
   DM_SOME.store(some, Ordering::Release);
   DM_USER.store(user, Ordering::Release);
   // SAFETY: `target` is the call's own `Div::child`, stored before the call
   // can reach the detour.
   let _ = ORIG_DM_CHILD.set(unsafe { std::mem::transmute::<usize, NameChildFn>(target) });
   let island = frame.island(phoenix_hook::x86::Abi::of(image).arg(3));
   // SAFETY: as in `install_name`.
   match unsafe { image.hook_call(site, &island, dm_child_detour as *const () as usize) } {
      Ok(_) => log::info!("desktop members: hooked the DM name @ {site:#x}"),
      Err(err) => log::warn!("desktop members: DM name hook failed: {err}"),
   }
}

unsafe extern "C" fn dm_child_detour(
   out: *mut c_void,
   div: *mut c_void,
   child: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some(orig) = ORIG_DM_CHILD.get().copied() else {
      return out;
   };
   // SAFETY: forwards `Div::child`'s own arguments.
   let row = unsafe { orig(out, div, child) };
   if !MEMBERS.active() || row.is_null() || frame.is_null() {
      return row;
   }
   // SAFETY: `frame` is what the DM row's decoded slots are addressed from,
   // and they hold the recipient's `Option<UserId>`, unset for group DMs.
   let user_id = unsafe {
      let slot = |at: &AtomicUsize| {
         frame
            .add(at.load(Ordering::Relaxed))
            .cast::<u64>()
            .read_unaligned()
      };
      if slot(&DM_SOME) == 0 {
         return row;
      }
      slot(&DM_USER)
   };
   decorate(row, user_id, DM_LEAD);
   row
}

/// The member row spaces its children 4 px apart and the DM row's name box
/// does not, so DM decorations add that space themselves.
const DM_LEAD: f32 = 4.0;

/// Points the calls adding the member's name to its row at
/// [`name_child_detour`], so decorations follow the name inside that row. The
/// islands hand the detour the row function's frame or the closure's
/// environment, which leads to the user id.
fn install_name(
   image: &Image<'static>,
   sites: &[usize],
   frame: Frame,
   closure_slot: Option<usize>,
   env: usize,
) {
   CLOSURE_SLOT.store(closure_slot.unwrap_or(ENV_IS_FRAME), Ordering::Release);
   ENV_USER_ID.store(env, Ordering::Release);
   let island = frame.island(phoenix_hook::x86::Abi::of(image).arg(3));
   for &site in sites {
      let Some(target) = callee_at(image, site) else {
         continue;
      };
      // SAFETY: `target` is the call's own `Div::child`, stored before a call
      // can reach the detour. ELF builds call identical copies of it, which
      // `member_row` checks.
      let _ = ORIG_NAME_CHILD.set(unsafe { std::mem::transmute::<usize, NameChildFn>(target) });
      // SAFETY: runs from `prepare` before Discord threads execute; the island
      // only sets the fourth argument register, which the three-argument
      // `Div::child` does not read.
      match unsafe { image.hook_call(site, &island, name_child_detour as *const () as usize) } {
         Ok(_) => log::info!("desktop members: hooked the member name @ {site:#x}"),
         Err(err) => log::warn!("desktop members: member name hook failed: {err}"),
      }
   }
}

unsafe extern "C" fn name_child_detour(
   out: *mut c_void,
   div: *mut c_void,
   child: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some(orig) = ORIG_NAME_CHILD.get().copied() else {
      return out;
   };
   // SAFETY: forwards `Div::child`'s own arguments.
   let row = unsafe { orig(out, div, child) };
   if !MEMBERS.active() || row.is_null() || frame.is_null() {
      return row;
   }
   // SAFETY: `frame` is the closure's environment, or what its decoded slot
   // holding the environment is addressed from; the environment holds a
   // pointer to the member's user id.
   let user_id = unsafe {
      let env = match CLOSURE_SLOT.load(Ordering::Relaxed) {
         ENV_IS_FRAME => frame,
         slot => frame.add(slot).cast::<*const u8>().read_unaligned(),
      };
      if env.is_null() {
         return row;
      }
      let id = env
         .add(ENV_USER_ID.load(Ordering::Relaxed))
         .cast::<*const u64>()
         .read_unaligned();
      if id.is_null() {
         return row;
      }
      id.read_unaligned()
   };
   decorate(row, user_id, 0.0);
   row
}

/// Appends what the member decorations drew for `user_id` to `row`, `lead`
/// pixels after the name.
fn decorate(row: *mut c_void, user_id: u64, lead: f32) {
   if user_id < MIN_SNOWFLAKE {
      return;
   }
   if let Some(lines) = lines_for(user_id) {
      let _ = std::panic::catch_unwind(|| gpui::append_pieces(row, &lines, lead));
   }
}

/// The text decorations drew for `user_id`, queueing them when unknown.
fn lines_for(user_id: u64) -> Option<Vec<gpui::Piece>> {
   let lines = MEMBERS
      .lookup(user_id)?
      .iter()
      .filter(|item| !item.text.is_empty() || !item.icons.is_empty())
      .map(RenderedAccessory::piece)
      .collect::<Vec<_>>();
   (!lines.is_empty()).then_some(lines)
}

#[cfg(arm64_desktop)]
mod arm64 {
   use std::cell::Cell;

   use super::{
      AtomicUsize,
      DM_LEAD,
      DmRow,
      Image,
      MEMBERS,
      NameChildFn,
      OnceLock,
      Ordering,
      c_void,
      decorate,
   };

   type DmRowFn = unsafe extern "C" fn(
      *mut c_void,
      *mut c_void,
      *const u8,
      *mut c_void,
      *mut c_void,
   ) -> *mut c_void;

   static ORIG_MEMBER_NAME: OnceLock<NameChildFn> = OnceLock::new();
   static MEMBER_ENV_USER_ID: AtomicUsize = AtomicUsize::new(0);

   static ORIG_DM_ROW: OnceLock<DmRowFn> = OnceLock::new();
   static ORIG_DIV_CHILD_ANY: OnceLock<NameChildFn> = OnceLock::new();
   static DM_NAME_RETURN: AtomicUsize = AtomicUsize::new(0);
   static DM_PROPS_SOME: AtomicUsize = AtomicUsize::new(0);
   static DM_PROPS_USER: AtomicUsize = AtomicUsize::new(0);

   thread_local! {
      static ACTIVE_DM_USER: Cell<u64> = const { Cell::new(0) };
   }

   /// Hooks the member name closure, `(sret, row, env) -> Div`, reading the
   /// user id behind `[env+env_user_id]`.
   pub fn install_member(image: &Image<'static>, closure: usize, env_user_id: usize) {
      MEMBER_ENV_USER_ID.store(env_user_id, Ordering::Release);
      // SAFETY: called from `prepare` before Discord threads run;
      // `member_name_detour` matches the closure's x86-style sret ABI.
      if let Some(orig) = unsafe {
         crate::hook_sret::<NameChildFn>(
            image,
            closure,
            member_name_detour as *const () as usize,
            "desktop members: member name hook failed",
         )
      } {
         let _ = ORIG_MEMBER_NAME.set(orig);
         log::info!(
            "desktop members: hooked member name closure @ {closure:#x} (env +{env_user_id:#x})"
         );
      }
   }

   /// Hooks the DM row and its `Div::child::<AnyElement>` (`child`), which
   /// decorates only the call adding the name box.
   pub fn install_dm(image: &Image<'static>, row: &DmRow, child: usize) {
      DM_PROPS_SOME.store(row.some, Ordering::Release);
      DM_PROPS_USER.store(row.user, Ordering::Release);
      DM_NAME_RETURN.store(row.site + 4, Ordering::Release);
      // SAFETY: called from `prepare` before Discord threads run; each detour
      // matches its target's x86-style sret ABI, `div_child_any_detour` with
      // the return address after `Div::child`'s two arguments.
      let hooked = unsafe {
         let Some(orig_row) = crate::hook_sret::<DmRowFn>(
            image,
            row.func,
            dm_row_detour as *const () as usize,
            "desktop members: DM row hook failed",
         ) else {
            return;
         };
         let _ = ORIG_DM_ROW.set(orig_row);
         match image.hook_sret_entry(child, div_child_any_detour as *const () as usize, Some(3)) {
            Ok(orig) => {
               let _ = ORIG_DIV_CHILD_ANY.set(std::mem::transmute::<usize, NameChildFn>(orig));
               true
            },
            Err(err) => {
               log::warn!("desktop members: DM child hook failed: {err}");
               false
            },
         }
      };
      if hooked {
         log::info!(
            "desktop members: hooked DM row @ {:#x} (name @ {:#x}, child {child:#x})",
            row.func,
            row.site
         );
      }
   }

   unsafe extern "C" fn member_name_detour(
      out: *mut c_void,
      row: *mut c_void,
      env: *mut c_void,
   ) -> *mut c_void {
      let Some(orig) = ORIG_MEMBER_NAME.get().copied() else {
         return out;
      };
      // SAFETY: forwards `member_name`'s own arguments.
      let result = unsafe { orig(out, row, env) };
      if !MEMBERS.active() || result.is_null() || env.is_null() {
         return result;
      }
      // SAFETY: `env` holds a pointer to the member's `u64` user id at the
      // decoded offset.
      let user_id = unsafe {
         let id_ptr = env
            .cast::<u8>()
            .add(MEMBER_ENV_USER_ID.load(Ordering::Relaxed))
            .cast::<*const u64>()
            .read_unaligned();
         if id_ptr.is_null() {
            return result;
         }
         id_ptr.read_unaligned()
      };
      decorate(result, user_id, 0.0);
      result
   }

   unsafe extern "C" fn dm_row_detour(
      out: *mut c_void,
      a0: *mut c_void,
      props: *const u8,
      a2: *mut c_void,
      a3: *mut c_void,
   ) -> *mut c_void {
      let Some(orig) = ORIG_DM_ROW.get().copied() else {
         return out;
      };
      let user_id = if MEMBERS.active() && !props.is_null() {
         // SAFETY: `props` holds the recipient's `Option<UserId>` at the
         // decoded offsets; `some == 0` for group DMs.
         unsafe {
            let some = props
               .add(DM_PROPS_SOME.load(Ordering::Relaxed))
               .cast::<u64>()
               .read_unaligned();
            if some != 0 {
               props
                  .add(DM_PROPS_USER.load(Ordering::Relaxed))
                  .cast::<u64>()
                  .read_unaligned()
            } else {
               0
            }
         }
      } else {
         0
      };
      let prev_user = ACTIVE_DM_USER.replace(user_id);
      // SAFETY: forwards `dm_row`'s own arguments.
      let res = unsafe { orig(out, a0, props, a2, a3) };
      ACTIVE_DM_USER.set(prev_user);
      res
   }

   unsafe extern "C" fn div_child_any_detour(
      out: *mut c_void,
      div: *mut c_void,
      child: *mut c_void,
      ret: usize,
   ) -> *mut c_void {
      let Some(orig) = ORIG_DIV_CHILD_ANY.get().copied() else {
         return out;
      };
      // SAFETY: forwards `Div::child`'s own arguments.
      let row = unsafe { orig(out, div, child) };
      let user_id = ACTIVE_DM_USER.get();
      if ret == DM_NAME_RETURN.load(Ordering::Relaxed) && user_id != 0 && !row.is_null() {
         decorate(row, user_id, DM_LEAD);
      }
      row
   }
}
