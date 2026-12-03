//! Plugin rows in the menus of server channels, threads, DMs, group DMs and
//! users (`ui.add-chat-action`).
//!
//! Each of those menus builds a `Vec<MenuItem>` and hands it to a tidy-up
//! ([`menu::chat_menus`]). The builders' entries note which chat the menu is
//! for, and each tidy-up's entry adds the rows before it runs, so it drops the
//! separator ours would leave doubled or at an end. Rows are built with the
//! message menu's item code ([`context_menu::append_chat_rows`]). x86-64 only.

use std::{
   cell::Cell,
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   ChatKind,
   ChatTarget,
   IconSpec,
   UiRefusal,
   WasmChatAction,
   store::{
      self,
      Cell as StoreCell,
   },
};
use phoenix_sigs::locate::menu::ChatMenus;

use crate::context_menu::{
   self,
   RawMenuVec,
};

type BuildFn = unsafe extern "C" fn(
   out: *mut c_void,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
) -> *mut c_void;
type TidyFn = unsafe extern "C" fn(
   out: *mut c_void,
   items: *mut RawMenuVec,
   a2: usize,
   a3: usize,
) -> *mut c_void;

/// A chat action's row.
#[derive(Clone, Debug)]
pub struct Row {
   pub id:          u64,
   pub label:       String,
   pub icon:        Option<String>,
   pub danger:      bool,
   pub conditional: bool,
}

/// What the menu being built opened on, as its builder was called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opened {
   Channel(u64),
   GroupDm(u64),
   User { user: u64, channel: Option<u64> },
}

static MENUS: OnceLock<ChatMenus> = OnceLock::new();
/// Each hook's trampoline, set as soon as it's in place so its detour never
/// runs without one.
static CHANNEL: OnceLock<BuildFn> = OnceLock::new();
static GROUP_DM: OnceLock<BuildFn> = OnceLock::new();
static USER: OnceLock<BuildFn> = OnceLock::new();
/// Each distinct tidy-up's trampoline, in the order [`tidies`] lists them.
static TIDY: [OnceLock<TidyFn>; 3] = [const { OnceLock::new() }; 3];
const TIDY_DETOURS: [TidyFn; 3] = [tidy_detour::<0>, tidy_detour::<1>, tidy_detour::<2>];
static ROWS: RwLock<Vec<Row>> = RwLock::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
   static OPENED: Cell<Option<Opened>> = const { Cell::new(None) };
}

/// Hooks the chat menu builders and their tidy-up, from `prepare`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::X86_CODE {
      return;
   }
   let menus = match crate::located::CHAT_MENUS.get(ix) {
      Ok(menus) => menus,
      Err(err) => {
         log::warn!("chat menus: {err}, skipping");
         return;
      },
   };
   let _ = MENUS.set(menus);
   let builders = [
      (
         &CHANNEL,
         menus.channel.func,
         channel_detour as *const () as usize,
      ),
      (
         &GROUP_DM,
         menus.group_dm.func,
         group_dm_detour as *const () as usize,
      ),
      (&USER, menus.user.func, user_detour as *const () as usize),
   ];
   for (orig, target, detour) in builders {
      // SAFETY: runs from `prepare` before Discord's threads; each detour
      // takes the 4 register and 4 stack words its target's arity (at most 8,
      // checked by the locator) fits in.
      if let Some(hooked) =
         unsafe { crate::hook::<BuildFn>(image, target, detour, "chat menus: hook failed") }
      {
         let _ = orig.set(hooked);
      }
   }
   for (slot, tidy) in tidies(&menus).into_iter().enumerate() {
      // SAFETY: as above; a tidy-up takes 2 registers.
      if let Some(hooked) = unsafe {
         crate::hook::<TidyFn>(
            image,
            tidy,
            TIDY_DETOURS[slot] as *const () as usize,
            "chat menus: hook failed",
         )
      } {
         let _ = TIDY[slot].set(hooked);
      }
   }
   log::info!("chat menus: {menus:x?}, hooked: {}", hooked());
}

/// The builders' tidy-ups, each once (2383 has two copies).
fn tidies(menus: &ChatMenus) -> Vec<usize> {
   let mut tidies = vec![menus.channel.tidy, menus.group_dm.tidy, menus.user.tidy];
   tidies.sort_unstable();
   tidies.dedup();
   tidies
}

/// Whether every builder and tidy-up is hooked.
fn hooked() -> bool {
   CHANNEL.get().is_some()
      && GROUP_DM.get().is_some()
      && USER.get().is_some()
      && MENUS
         .get()
         .is_some_and(|menus| (0..tidies(menus).len()).all(|slot| TIDY[slot].get().is_some()))
}

/// Adds `action`'s row, refused when this build's menus weren't hooked.
pub fn added(action: &WasmChatAction) -> Result<(), UiRefusal> {
   if !hooked() || !context_menu::builds_items() {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   let row = Row {
      id:          action.id,
      label:       action.row.label.clone(),
      icon:        match &action.row.icon {
         Some(IconSpec::Mana(name)) => Some(name.clone()),
         Some(IconSpec::Svg(_) | IconSpec::Url(_)) | None => None,
      },
      danger:      action.row.danger,
      conditional: action.conditional,
   };
   let mut rows = ROWS.write().unwrap_or_else(PoisonError::into_inner);
   rows.push(row);
   ACTIVE.store(true, Ordering::Release);
   drop(rows);
   forget_shown();
   Ok(())
}

pub fn removed(action: u64) {
   let mut rows = ROWS.write().unwrap_or_else(PoisonError::into_inner);
   rows.retain(|row| row.id != action);
   ACTIVE.store(!rows.is_empty(), Ordering::Release);
   drop(rows);
   forget_shown();
}

/// Runs `build` with `opened` noted for the tidy-up it reaches, when any
/// plugin has a row.
fn building(
   opened: impl FnOnce() -> Option<Opened>,
   build: impl FnOnce() -> *mut c_void,
) -> *mut c_void {
   if !ACTIVE.load(Ordering::Acquire) {
      return build();
   }
   let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(opened))
      .ok()
      .flatten();
   let before = OPENED.replace(opened);
   let out = build();
   OPENED.set(before);
   out
}

unsafe extern "C" fn channel_detour(
   out: *mut c_void,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
) -> *mut c_void {
   let Some(orig) = CHANNEL.get() else {
      return out;
   };
   building(
      || Some(Opened::Channel(a1 as u64)),
      // SAFETY: forwards every argument to the original builder.
      || unsafe { orig(out, a1, a2, a3, s0, s1, s2, s3) },
   )
}

unsafe extern "C" fn group_dm_detour(
   out: *mut c_void,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
) -> *mut c_void {
   let Some(orig) = GROUP_DM.get() else {
      return out;
   };
   building(
      || Some(Opened::GroupDm(a1 as u64)),
      // SAFETY: forwards every argument to the original builder.
      || unsafe { orig(out, a1, a2, a3, s0, s1, s2, s3) },
   )
}

unsafe extern "C" fn user_detour(
   out: *mut c_void,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
) -> *mut c_void {
   let (Some(orig), Some(menus)) = (USER.get(), MENUS.get()) else {
      return out;
   };
   let opened = || {
      let args = [out as usize, a1, a2, a3, s0, s1, s2, s3];
      let input = *args.get(menus.input)? as *const u8;
      let dm = menus.dm;
      if input.is_null() || dm < 8 {
         return None;
      }
      // SAFETY: the locator found the builder reading an `Option<ChannelId>`
      // at `dm` in the input this argument points to, live for the call.
      let (some, channel) = unsafe {
         (
            input.add(dm - 8).read(),
            input.add(dm).cast::<u64>().read_unaligned(),
         )
      };
      Some(Opened::User {
         user:    a1 as u64,
         channel: (some != 0).then_some(channel),
      })
   };
   building(
      opened,
      // SAFETY: forwards every argument to the original builder.
      || unsafe { orig(out, a1, a2, a3, s0, s1, s2, s3) },
   )
}

unsafe extern "C" fn tidy_detour<const SLOT: usize>(
   out: *mut c_void,
   items: *mut RawMenuVec,
   a2: usize,
   a3: usize,
) -> *mut c_void {
   let Some(orig) = TIDY[SLOT].get() else {
      return out;
   };
   if let Some(opened) = OPENED.take()
      && !items.is_null()
   {
      let _ = std::panic::catch_unwind(|| {
         let (chat, rows) = shown(opened);
         context_menu::append_chat_rows(items, &rows, chat);
      });
   }
   // SAFETY: forwards every argument to the original tidy-up.
   unsafe { orig(out, items, a2, a3) }
}

/// GPUI rebuilds an open menu every frame, so its chat is looked up and its
/// plugins asked again only past this age.
const FRESH: Duration = Duration::from_millis(500);

/// The chat a menu opened on, and the rows shown on it.
struct Shown {
   opened: Opened,
   at:     Instant,
   chat:   ChatTarget,
   rows:   Vec<Row>,
}

/// What the last menu showed.
static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

fn forget_shown() {
   *SHOWN.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// The chat `opened` is and the rows the plugins show on it.
fn shown(opened: Opened) -> (ChatTarget, Vec<Row>) {
   if let Some(shown) = SHOWN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|shown| shown.opened == opened && shown.at.elapsed() < FRESH)
   {
      return (shown.chat, shown.rows.clone());
   }
   let chat = target(opened, cached_channel);
   let rows = ROWS
      .read()
      .map_or_else(|_| Vec::new(), |rows| rows.clone())
      .into_iter()
      .filter(|row| !row.conditional || phoenix_runtime::wasm_chat_action_visible(row.id, chat))
      .collect::<Vec<_>>();
   *SHOWN.lock().unwrap_or_else(PoisonError::into_inner) = Some(Shown {
      opened,
      at: Instant::now(),
      chat,
      rows: rows.clone(),
   });
   (chat, rows)
}

/// A channel as Phoenix's cache has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cached {
   kind:  i64,
   guild: Option<u64>,
}

const DM: i64 = 1;
/// Announcement, public and private threads.
const THREADS: [i64; 3] = [10, 11, 12];

/// The chat `opened` is, telling threads from channels and DMs from other
/// users' menus by what `cached` says of the channel.
fn target(opened: Opened, cached: impl Fn(u64) -> Option<Cached>) -> ChatTarget {
   match opened {
      Opened::Channel(id) => {
         let found = cached(id);
         ChatTarget {
            kind:    if found.is_some_and(|found| THREADS.contains(&found.kind)) {
               ChatKind::Thread
            } else {
               ChatKind::Channel
            },
            channel: Some(id),
            guild:   found.and_then(|found| found.guild),
            user:    None,
         }
      },
      Opened::GroupDm(id) => {
         ChatTarget {
            kind:    ChatKind::GroupDm,
            channel: Some(id),
            guild:   None,
            user:    None,
         }
      },
      Opened::User { user, channel } => {
         // The menu of someone in a group DM or server can carry that chat,
         // which isn't theirs to clear.
         let dm = channel.filter(|&id| cached(id).is_some_and(|found| found.kind == DM));
         ChatTarget {
            kind:    if dm.is_some() {
               ChatKind::Dm
            } else {
               ChatKind::User
            },
            channel: dm,
            guild:   None,
            user:    Some(user),
         }
      },
   }
}

/// Channel `id`'s type and guild in Phoenix's store.
fn cached_channel(id: u64) -> Option<Cached> {
   let state = phoenix_runtime::state()?;
   let database = store::database(&state.files_dir()).ok()?;
   // Phoenix keys channels `<guild>:<channel>`, each zero-padded to 20 digits.
   let rows = store::query(
      &database,
      "SELECT json_extract(CAST(v AS TEXT), '$.type') AS type, CAST(json_extract(CAST(v AS TEXT), \
       '$.guild_id') AS TEXT) AS guild FROM channels WHERE k LIKE ? LIMIT 1",
      &[format!("%:{id:020}")],
   )
   .ok()?;
   let StoreCell::Integer(kind) = rows.first("type")? else {
      return None;
   };
   Some(Cached {
      kind:  *kind,
      guild: rows
         .first("guild")
         .and_then(StoreCell::text)
         .and_then(|text| text.parse().ok()),
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   fn cache(id: u64) -> Option<Cached> {
      match id {
         1 => {
            Some(Cached {
               kind:  0,
               guild: Some(9),
            })
         },
         2 => {
            Some(Cached {
               kind:  11,
               guild: Some(9),
            })
         },
         3 => {
            Some(Cached {
               kind:  DM,
               guild: None,
            })
         },
         4 => {
            Some(Cached {
               kind:  3,
               guild: None,
            })
         },
         _ => None,
      }
   }

   #[test]
   fn channels_and_threads_carry_their_guild() {
      let channel = target(Opened::Channel(1), cache);
      assert_eq!((channel.kind, channel.guild), (ChatKind::Channel, Some(9)));
      assert_eq!(target(Opened::Channel(2), cache).kind, ChatKind::Thread);
      let unknown = target(Opened::Channel(5), cache);
      assert_eq!(
         (unknown.kind, unknown.channel, unknown.guild),
         (ChatKind::Channel, Some(5), None)
      );
   }

   #[test]
   fn users_are_dms_only_with_a_dm_channel() {
      let dm = target(
         Opened::User {
            user:    7,
            channel: Some(3),
         },
         cache,
      );
      assert_eq!(
         (dm.kind, dm.channel, dm.user),
         (ChatKind::Dm, Some(3), Some(7))
      );
      for channel in [None, Some(1), Some(4), Some(5)] {
         let user = target(Opened::User { user: 7, channel }, cache);
         assert_eq!(
            (user.kind, user.channel, user.user),
            (ChatKind::User, None, Some(7))
         );
      }
      let group = target(Opened::GroupDm(4), cache);
      assert_eq!((group.kind, group.channel), (ChatKind::GroupDm, Some(4)));
   }
}
