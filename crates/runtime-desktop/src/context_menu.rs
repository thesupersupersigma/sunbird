//! Native GPUI message context menu (`phoenix.ui.addMessageAction`) for
//! Desktop Phoenix.
//!
//! Hooks Discord's `MessageContextMenu` item builder (called by both the
//! right-click context menu and the `...` message action popover), reads
//! `message_id` and `channel_id` from the input before Discord consumes it,
//! and appends a native `MenuItem::Separator` plus each visible plugin
//! `MenuItem::Action` with a native `Rc<dyn Fn>` click callback. It also drops
//! the built-in items plugins hide (`ui.hide-message-items`).

use std::{
   collections::{
      HashMap,
      VecDeque,
   },
   ffi::c_void,
   ptr,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   ChatTarget,
   ChoiceSpec,
   IconSpec,
   UiRefusal,
   WasmAction,
   WasmTab,
};
use phoenix_sigs::{
   layout,
   locate::menu::{
      MenuLayout,
      SubmenuLayout,
      icon_names,
   },
};

use crate::{
   double_click,
   gpui::{
      self,
      RcFnVtbl,
      Scratch,
      SharedString,
   },
};

/// `Vec<MenuItem>` in Discord's Rust ABI (`[cap, ptr, len]`).
#[repr(C)]
pub struct RawMenuVec {
   cap: usize,
   ptr: *mut c_void,
   len: usize,
}

type RawMenuItem = Scratch<{ layout::SCRATCH_CAP }>;

type BuildMenuFn = unsafe extern "C" fn(
   sret: *mut RawMenuVec,
   input: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
) -> *mut RawMenuVec;

type PropsNewFn = unsafe extern "C" fn(*mut u8, *const SharedString, u8, u8) -> *mut u8;
type WithIdFn =
   unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, *const u8, usize) -> *mut RawMenuItem;
type WithIconFn = unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, u16) -> *mut RawMenuItem;
type WithColorFn = unsafe extern "C" fn(*mut RawMenuItem, *mut RawMenuItem, u8) -> *mut RawMenuItem;
type VecPushFn = unsafe extern "C" fn(*mut RawMenuVec, *mut RawMenuItem);
type ItemDropFn = unsafe extern "C" fn(*mut u8);

struct MenuSymbols {
   /// x86's [`BuildMenuFn`]; arm64 keeps its own in `arm64::ORIG`.
   orig_build:        Option<BuildMenuFn>,
   msg_ptr_offset:    usize,
   msg_id_offset:     usize,
   channel_id_offset: usize,
   props_new:         PropsNewFn,
   with_id:           WithIdFn,
   with_icon:         WithIconFn,
   /// Not located on arm64, where danger items keep the default color.
   with_color:        Option<WithColorFn>,
   vec_push:          VecPushFn,
   /// `MenuItem::Separator`'s tag, `None` when arm64's push doesn't decode.
   separator_tag:     Option<u64>,
   layout:            MenuLayout,
   /// Where `with_id` keeps a short id inline, its length byte first.
   id_offset:         Option<usize>,
   /// Without it, plugin submenus show their items inline.
   submenu:           Option<SubmenuLayout>,
   /// `drop_in_place::<MenuItem>`. Without it, no built-in item is hidden.
   item_drop:         Option<ItemDropFn>,
}

// SAFETY: function pointers and plain struct offsets into `Discord.exe`.
unsafe impl Send for MenuSymbols {}
unsafe impl Sync for MenuSymbols {}

static MENU_SYMS: OnceLock<MenuSymbols> = OnceLock::new();

/// Snapshot of one registered `phoenix.ui.addMessageAction` item, read on the
/// GPUI thread when a message context menu opens.
#[derive(Clone, Debug)]
pub struct ActionMeta {
   pub id:          u64,
   pub label:       String,
   pub icon:        Option<String>,
   pub danger:      bool,
   pub priority:    i32,
   pub has_visible: bool,
   /// The action whose submenu this one sits in.
   pub parent:      Option<u64>,
   pub owner:       Owner,
}

/// Which engine runs an action.
#[derive(Clone, Copy, Debug)]
pub enum Owner {
   Js,
   /// Wasm action `action`, or its submenu row `child`.
   Wasm { action: u64, child: Option<u32> },
   /// Wasm profile tab `tab`, opened for the message's author.
   Tab(u64),
}

static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Whether a wasm plugin hides built-in items.
static HIDING: AtomicBool = AtomicBool::new(false);
static ACTIONS: LazyLock<RwLock<Vec<ActionMeta>>> = LazyLock::new(|| RwLock::new(Vec::new()));
static JS_ACTIONS: RwLock<Vec<ActionMeta>> = RwLock::new(Vec::new());
static WASM_ACTIONS: RwLock<Vec<ActionMeta>> = RwLock::new(Vec::new());

/// What an opaque click token stored inside `RcInner::action_id` runs when
/// the user clicks it: a message action on its message, or a chat action
/// ([`crate::chat_menu`]) on its chat.
#[derive(Clone, Copy)]
enum PendingClick {
   Message {
      action:  u64,
      message: u64,
      channel: u64,
   },
   Chat {
      action: u64,
      chat:   ChatTarget,
   },
}

const MAX_PENDING_CLICKS: usize = 512;

struct ClickTable<T = PendingClick> {
   order: VecDeque<u64>,
   map:   HashMap<u64, T>,
}

impl<T> ClickTable<T> {
   /// Keeps `value` under a fresh token, forgetting the oldest past
   /// [`MAX_PENDING_CLICKS`].
   fn insert(&mut self, value: T) -> u64 {
      let token = NEXT_CLICK_TOKEN.fetch_add(1, Ordering::Relaxed);
      while self.order.len() >= MAX_PENDING_CLICKS {
         if let Some(old) = self.order.pop_front() {
            self.map.remove(&old);
         }
      }
      self.order.push_back(token);
      self.map.insert(token, value);
      token
   }
}

static NEXT_CLICK_TOKEN: AtomicU64 = AtomicU64::new(1);
static CLICKS: LazyLock<Mutex<ClickTable>> = LazyLock::new(|| {
   Mutex::new(ClickTable {
      order: VecDeque::new(),
      map:   HashMap::new(),
   })
});
static WORKER_TX: OnceLock<mpsc::Sender<PendingClick>> = OnceLock::new();

/// A plugin submenu's children, found again when its builder runs.
#[derive(Clone, Copy)]
struct PendingSubmenu {
   parent:  u64,
   message: u64,
   channel: u64,
}

static SUBMENUS: LazyLock<Mutex<ClickTable<PendingSubmenu>>> = LazyLock::new(|| {
   Mutex::new(ClickTable {
      order: VecDeque::new(),
      map:   HashMap::new(),
   })
});

/// Plugin submenus' builder vtable, entering [`build_submenu`] through an
/// `sret_callee` thunk on arm64.
static SUBMENU_VTBL: OnceLock<RcFnVtbl> = OnceLock::new();

static MENU_ACTION_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     menu_action_callback as *const c_void,
   call_mut:      menu_action_callback as *const c_void,
   call:          menu_action_callback as *const c_void,
   extra:         ptr::null(),
};

/// Updates the menu-thread snapshot of registered `addMessageAction` entries.
pub fn sync_actions(items: Vec<ActionMeta>) {
   if let Ok(mut guard) = JS_ACTIONS.write() {
      *guard = items;
   }
   merge();
}

/// Adds wasm action `action`'s row and submenu rows.
pub fn wasm_added(action: &WasmAction) {
   // Clear of JS actions' ids, which count up from 1.
   static NEXT: AtomicU64 = AtomicU64::new(1 << 48);
   let meta = |choice: &ChoiceSpec, parent: Option<u64>, child| {
      ActionMeta {
         id: NEXT.fetch_add(1, Ordering::Relaxed),
         label: choice.label.clone(),
         icon: match &choice.icon {
            Some(IconSpec::Mana(name)) => Some(name.clone()),
            Some(IconSpec::Svg(_) | IconSpec::Url(_)) | None => None,
         },
         danger: choice.danger,
         priority: action.priority,
         has_visible: action.conditional && parent.is_none(),
         parent,
         owner: Owner::Wasm {
            action: action.id,
            child,
         },
      }
   };
   let row = meta(&action.row, None, None);
   let parent = row.id;
   let rows = std::iter::once(row).chain(
      action
         .children
         .iter()
         .zip(0..)
         .map(|(child, index)| meta(child, Some(parent), Some(index))),
   );
   if let Ok(mut guard) = WASM_ACTIONS.write() {
      guard.extend(rows);
   }
   merge();
}

/// Wasm profile tab `tab` as a row that opens it for the message's author.
pub fn tab_added(tab: &WasmTab) {
   static NEXT: AtomicU64 = AtomicU64::new(1 << 56);
   let row = ActionMeta {
      id:          NEXT.fetch_add(1, Ordering::Relaxed),
      label:       tab.title.clone(),
      icon:        None,
      danger:      false,
      priority:    tab.priority,
      has_visible: false,
      parent:      None,
      owner:       Owner::Tab(tab.id),
   };
   if let Ok(mut guard) = WASM_ACTIONS.write() {
      guard.push(row);
   }
   merge();
}

pub fn tab_removed(tab: u64) {
   if let Ok(mut guard) = WASM_ACTIONS.write() {
      guard.retain(|meta| !matches!(meta.owner, Owner::Tab(id) if id == tab));
   }
   merge();
}

/// The author of the message in `json`, as Phoenix serialized it.
fn author_of(json: &str) -> Option<u64> {
   #[derive(serde::Deserialize)]
   struct Author {
      id: String,
   }

   #[derive(serde::Deserialize)]
   struct Message {
      author: Option<Author>,
   }

   serde_json::from_str::<Message>(json).ok()?.author?.id.parse().ok()
}

pub fn wasm_removed(action: u64) {
   if let Ok(mut guard) = WASM_ACTIONS.write() {
      guard.retain(|meta| !matches!(meta.owner, Owner::Wasm { action: id, .. } if id == action));
   }
   merge();
}

/// Rebuilds the menu's snapshot from both engines' actions.
fn merge() {
   let mut items = [&JS_ACTIONS, &WASM_ACTIONS]
      .iter()
      .filter_map(|list| list.read().ok().map(|list| list.clone()))
      .flatten()
      .collect::<Vec<_>>();
   items.sort_by_key(|item| (item.priority, item.id));
   let len = items.len();
   if let Ok(mut guard) = ACTIONS.write() {
      *guard = items;
   }
   ACTIVE_COUNT.store(len, Ordering::Release);
   if len > 0 {
      ensure_worker();
   }
}

fn ensure_worker() -> &'static mpsc::Sender<PendingClick> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<PendingClick>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-act".to_owned())
         .spawn(move || {
            while let Ok(click) = rx.recv() {
               let (id, message, channel) = match click {
                  PendingClick::Chat { action, chat } => {
                     phoenix_runtime::wasm_chat_action_press(action, chat);
                     continue;
                  },
                  PendingClick::Message {
                     action,
                     message,
                     channel,
                  } => (action, message, channel),
               };
               let owner = ACTIONS
                  .read()
                  .ok()
                  .and_then(|actions| Some(actions.iter().find(|meta| meta.id == id)?.owner));
               match owner {
                  Some(Owner::Wasm { action, child }) => {
                     phoenix_runtime::wasm_action_press(
                        action,
                        child,
                        &message_json(message, channel),
                     );
                  },
                  Some(Owner::Tab(tab)) => {
                     match author_of(&message_json(message, channel)) {
                        Some(user) => phoenix_runtime::wasm_tab_opened(tab, user),
                        None => phoenix_ui_desktop::toast("This message has no author to show"),
                     }
                  },
                  Some(Owner::Js) => {
                     if let Some(engine) = phoenix_runtime::engine() {
                        crate::js::ui::invoke_message_action(&engine, id, message, channel);
                     }
                  },
                  None => {},
               }
            }
         });
      tx
   })
}

fn register_click(click: PendingClick) -> u64 {
   CLICKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(click)
}

unsafe extern "C" fn menu_action_callback(
   data: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if data.is_null() {
      return;
   }
   // SAFETY: `data` points to `RcInner::action_id` allocated by `alloc_rc_u64`.
   let token = unsafe { ptr::read_unaligned(data) };
   let click = CLICKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .map
      .get(&token)
      .copied();
   if let Some(click) = click {
      let _ = ensure_worker().send(click);
   }
}

/// Message `message_id` as the menu or Phoenix's cache has it, or only its
/// ids when neither does.
fn message_json(message_id: u64, channel_id: u64) -> String {
   menu_message(message_id)
      .or_else(|| crate::rows::json(message_id).map(|json| json.to_string()))
      .unwrap_or_else(|| {
         #[derive(serde::Serialize)]
         struct Ids {
            id:         String,
            channel_id: String,
         }
         serde_json::to_string(&Ids {
            id:         message_id.to_string(),
            channel_id: channel_id.to_string(),
         })
         .unwrap_or_default()
      })
}

/// Mana's icon names in id order, from [`icon_names`].
static ICON_NAMES: OnceLock<Vec<String>> = OnceLock::new();

/// `icon`'s name in the running build's Mana set, as [`map_icon`] reads it.
pub fn mana_name(icon: &str) -> Option<&'static str> {
   let id = map_icon(Some(icon))?;
   ICON_NAMES.get()?.get(usize::from(id)).map(String::as_str)
}

/// A plugin's icon as a Mana icon id: `res://ic_mana_angle_brackets` is
/// `AngleBrackets`. Without an icon, the puzzle piece mobile shows too.
pub fn map_icon(icon: Option<&str>) -> Option<u16> {
   let Some(names) = ICON_NAMES.get() else {
      return legacy_icon(icon?);
   };
   let id = |name: &str| {
      names
         .binary_search_by(|probe| probe.as_str().cmp(name))
         .ok()
         .and_then(|at| u16::try_from(at).ok())
   };
   let Some(icon) = icon else {
      return id("PuzzlePiecePlus");
   };
   let snake = icon.rsplit('/').next().unwrap_or(icon);
   let snake = snake.strip_prefix("ic_mana_").unwrap_or(snake);
   let camel: String = snake
      .split('_')
      .map(|word| {
         let mut chars = word.chars();
         chars.next().map_or_else(String::new, |first| {
            first.to_ascii_uppercase().to_string() + chars.as_str()
         })
      })
      .collect();
   id(&camel)
      .or_else(|| id(alias(snake)?))
      .or_else(|| id("PuzzlePiecePlus"))
}

/// The icon Mana names differently from mobile's drawable.
fn alias(icon: &str) -> Option<&'static str> {
   if icon.contains("delete") || icon.contains("trash") {
      Some("Trash")
   } else if icon.contains("copy_id") {
      Some("Id")
   } else if icon.contains("link") {
      Some("Link")
   } else if icon.contains("copy") || icon.contains("code") {
      Some("Copy")
   } else {
      None
   }
}

/// Mana icon ids seen on 2026-11 Windows builds, for a build whose icon table
/// isn't found.
fn legacy_icon(icon: &str) -> Option<u16> {
   if icon.contains("delete") || icon.contains("trash") {
      Some(0x280)
   } else if icon.contains("copy_id") || icon.contains("id") {
      Some(0x15B)
   } else if icon.contains("link") {
      Some(0x177)
   } else if icon.contains("copy") || icon.contains("angle_brackets") || icon.contains("code") {
      Some(0x099)
   } else {
      None
   }
}

/// Locates and hooks `MessageContextMenu` from `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   match crate::located::get("menu::icon_names", || icon_names(image)) {
      Ok(names) => {
         let _ = ICON_NAMES.set(names);
      },
      Err(err) => log::warn!("desktop context menu: {err}, menu icons from the built-in list"),
   }
   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      arm64::install(image, ix);
      return;
   }
   let menu = match crate::located::MESSAGE_CONTEXT_MENU.get(ix) {
      Ok(menu) => menu,
      Err(err) => {
         log::warn!("desktop context menu: {err}, skipping");
         return;
      },
   };

   // SAFETY: runs from `prepare` before Discord threads execute;
   // `build_context_menu_detour` matches `MessageContextMenu`'s 8-arg sret ABI.
   let Some(orig_build) = (unsafe {
      crate::hook::<BuildMenuFn>(
         image,
         menu.build_fn,
         build_context_menu_detour as *const () as usize,
         "desktop context menu: hook failed",
      )
   }) else {
      return;
   };

   // SAFETY: every address was validated by `menu::message_context_menu`.
   let syms = unsafe {
      MenuSymbols {
         orig_build:        Some(orig_build),
         msg_ptr_offset:    menu.message,
         msg_id_offset:     menu.message_id_offset,
         channel_id_offset: menu.message_channel_offset,
         props_new:         std::mem::transmute::<usize, PropsNewFn>(menu.props_new),
         with_id:           std::mem::transmute::<usize, WithIdFn>(menu.with_id),
         with_icon:         std::mem::transmute::<usize, WithIconFn>(menu.with_icon),
         with_color:        menu
            .with_color
            .map(|func| std::mem::transmute::<usize, WithColorFn>(func)),
         vec_push:          std::mem::transmute::<usize, VecPushFn>(menu.vec_push),
         separator_tag:     Some(layout::MENU_ITEM_SEPARATOR_TAG),
         layout:            menu.layout,
         id_offset:         None,
         submenu:           submenu(ix),
         item_drop:         item_drop(ix),
      }
   };
   let syms = MenuSymbols {
      id_offset: inline_id_offset(&syms),
      ..syms
   };
   let _ = MENU_SYMS.set(syms);
   log::info!(
      "desktop context menu: hooked MessageContextMenu @ {:#x} (msg +{:#x}, id +{:#x}, ch +{:#x}) \
       {:x?}",
      menu.build_fn,
      menu.message,
      menu.message_id_offset,
      menu.message_channel_offset,
      menu.layout,
   );
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn build_context_menu_detour(
   sret: *mut RawMenuVec,
   input: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
) -> *mut RawMenuVec {
   let Some(syms) = MENU_SYMS.get() else {
      return sret;
   };

   // Read `message_id` and `channel_id` BEFORE calling `orig_build`, because
   // `MessageContextMenu` takes `input` by value and drops it before returning.
   let wanted = ACTIVE_COUNT.load(Ordering::Acquire) > 0
      || HIDING.load(Ordering::Acquire)
      || double_click::pending();
   let (message_id, channel_id) = if wanted && !input.is_null() {
      // SAFETY: `input` is a live `MessageContextMenuInput`; offsets were
      // decoded from `MessageContextMenu` and its permission check callee.
      unsafe {
         let bytes = input.cast::<u8>();
         let mid = bytes.add(syms.msg_id_offset).cast::<u64>().read_unaligned();
         let msg_ptr = bytes
            .add(syms.msg_ptr_offset)
            .cast::<*const u8>()
            .read_unaligned();
         let cid = if msg_ptr.is_null() {
            0
         } else {
            remember_message(msg_ptr, mid);
            msg_ptr
               .add(syms.channel_id_offset)
               .cast::<u64>()
               .read_unaligned()
         };
         (mid, cid)
      }
   } else {
      (0, 0)
   };

   let Some(orig_build) = syms.orig_build else {
      return sret;
   };
   // SAFETY: forwards all arguments verbatim to the original menu builder.
   let out = unsafe { orig_build(sret, input, a2, a3, s0, s1, s2, s3) };

   if !sret.is_null()
      && let Some(press) = double_click::take_press(message_id)
      && std::panic::catch_unwind(|| press_item(syms, sret, &press.item, press.window, press.app))
         .unwrap_or(false)
   {
      double_click::pressed(message_id);
      return out;
   }
   if !sret.is_null() && double_click::hidden(message_id) {
      // SAFETY: `sret` is the builder's `Vec<MenuItem>`; see `press_item`.
      unsafe { (*sret).len = 0 };
      return out;
   }

   if message_id == 0 || sret.is_null() {
      return out;
   }
   if HIDING.load(Ordering::Acquire) {
      let _ = std::panic::catch_unwind(|| hide_items(syms, sret, message_id, channel_id));
   }
   if ACTIVE_COUNT.load(Ordering::Acquire) == 0 {
      return out;
   }

   let _ = std::panic::catch_unwind(|| {
      append_plugin_actions(syms, sret, message_id, channel_id);
   });
   out
}

/// The JSON of the message the last menu opened on, read from Discord's memory
/// while the menu's input still holds it.
static MENU_MESSAGE: Mutex<Option<(u64, std::time::Instant, String)>> = Mutex::new(None);
/// GPUI rebuilds an open menu every frame, so its message is serialized again
/// only past this age, which still catches an edit before the next menu.
const MENU_MESSAGE_FRESH: std::time::Duration = std::time::Duration::from_millis(500);

/// Serializes the message at `message` for the menu built for it.
///
/// # Safety
///
/// `message` points to the live `Message` the menu is built for.
unsafe fn remember_message(message: *const u8, id: u64) {
   if MENU_MESSAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|(held, at, _)| *held == id && at.elapsed() < MENU_MESSAGE_FRESH)
   {
      return;
   }
   // SAFETY: the caller's `message` is live for this call.
   if let Some(json) = unsafe { crate::message::json(message, id) } {
      *MENU_MESSAGE.lock().unwrap_or_else(PoisonError::into_inner) =
         Some((id, std::time::Instant::now(), json));
   }
}

/// The JSON of message `id`, when the last menu was opened on it.
pub fn menu_message(id: u64) -> Option<String> {
   MENU_MESSAGE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|(held, ..)| *held == id)
      .map(|(.., json)| json.clone())
}

/// Discord's `drop_in_place::<MenuItem>`, which hiding items needs.
fn item_drop(ix: &crate::located::LazyIndex<'_>) -> Option<ItemDropFn> {
   let func = crate::located::MENU_ITEM_DROP
      .get(ix)
      .inspect_err(|err| log::warn!("desktop context menu: {err}, built-in items stay"))
      .ok()?;
   // SAFETY: located as `drop_in_place::<MenuItem>`, which takes the item.
   Some(unsafe { std::mem::transmute::<usize, ItemDropFn>(func) })
}

/// Turns hiding built-in items on or off, refused when this build's items
/// can't be told apart or dropped.
pub fn hide_items_on(on: bool) -> Result<(), UiRefusal> {
   let can = MENU_SYMS
      .get()
      .is_some_and(|syms| syms.item_drop.is_some() && syms.id_offset.is_some());
   if on && !can {
      return Err(UiRefusal::NotFoundInThisBuild);
   }
   HIDING.store(on, Ordering::Release);
   Ok(())
}

/// The ids plugins hide on the last message asked about, and when.
static HIDDEN: Mutex<Option<(u64, std::time::Instant, Vec<String>)>> = Mutex::new(None);

/// The ids plugins hide on `message`, asked again only past
/// [`MENU_MESSAGE_FRESH`] since GPUI rebuilds an open menu every frame.
fn hidden_ids(message: u64, channel: u64) -> Vec<String> {
   if let Some((_, _, ids)) = HIDDEN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|(held, at, _)| *held == message && at.elapsed() < MENU_MESSAGE_FRESH)
   {
      return ids.clone();
   }
   let ids = phoenix_runtime::wasm_hidden_message_items(&message_json(message, channel));
   *HIDDEN.lock().unwrap_or_else(PoisonError::into_inner) =
      Some((message, std::time::Instant::now(), ids.clone()));
   ids
}

/// The id `with_id` gave `item`, an action or a submenu, when it's inline.
fn item_id<'a>(syms: &MenuSymbols, item: &'a [u8]) -> Option<&'a [u8]> {
   let at = &syms.layout;
   let tag = u64::from_le_bytes(item.get(..8)?.try_into().ok()?);
   // Both keep their props whole, so the id sits as far into them.
   let props = if tag == at.action_tag {
      at.props
   } else {
      syms.submenu.filter(|submenu| submenu.tag == tag)?.props
   };
   let id_at = (syms.id_offset? + props).checked_sub(at.props)?;
   let len = usize::from(*item.get(id_at)?);
   item.get(id_at + 1..id_at + 1 + len)
}

/// Drops the items of `vec` plugins hide on `message`, then the separators
/// that leaves doubled or at either end.
fn hide_items(syms: &MenuSymbols, vec: *mut RawMenuVec, message: u64, channel: u64) {
   if syms.item_drop.is_none() {
      return;
   }
   let hidden = hidden_ids(message, channel);
   if !hidden.is_empty() {
      drop_hidden(syms, vec, &hidden);
   }
}

/// [`hide_items`] with the ids to hide.
fn drop_hidden(syms: &MenuSymbols, vec: *mut RawMenuVec, hidden: &[String]) {
   let Some(drop_item) = syms.item_drop else {
      return;
   };
   let hides = |item: &[u8]| {
      item_id(syms, item).is_some_and(|id| hidden.iter().any(|hide| hide.as_bytes() == id))
   };
   // SAFETY: `vec` is the `Vec<MenuItem>` the builder just returned.
   if unsafe { retain_items(syms, drop_item, vec, |item, _| !hides(item)) } == 0 {
      return;
   }
   let Some(separator) = syms.separator_tag else {
      return;
   };
   let is_separator = |item: &[u8]| item.get(..8) == Some(&separator.to_le_bytes()[..]);
   // SAFETY: as above.
   unsafe {
      retain_items(syms, drop_item, vec, |item, last| {
         !is_separator(item) || last.is_some_and(|last| !is_separator(last))
      });
      let size = syms.layout.size;
      let len = (*vec).len;
      if len > 0 {
         let last = (*vec).ptr.cast::<u8>().add((len - 1) * size);
         if is_separator(std::slice::from_raw_parts(last, size)) {
            drop_item(last);
            (*vec).len = len - 1;
         }
      }
   }
}

/// Keeps the items of `vec` that `keep` takes, given each one and the last
/// one kept, in order, and drops the rest. How many it dropped.
///
/// # Safety
///
/// `vec` is a live `Vec<MenuItem>` of `syms.layout`, and `drop_item` drops one.
unsafe fn retain_items(
   syms: &MenuSymbols,
   drop_item: ItemDropFn,
   vec: *mut RawMenuVec,
   mut keep: impl FnMut(&[u8], Option<&[u8]>) -> bool,
) -> usize {
   let size = syms.layout.size;
   // SAFETY: the caller's `vec` holds `len` items `size` bytes apart; each
   // kept one moves down into a slot already dropped or moved from, so no
   // item is dropped twice or lost.
   unsafe {
      let base = (*vec).ptr.cast::<u8>();
      let len = (*vec).len;
      let mut kept = 0_usize;
      for index in 0..len {
         let item = base.add(index * size);
         let last = kept
            .checked_sub(1)
            .map(|last| std::slice::from_raw_parts(base.add(last * size), size));
         if keep(std::slice::from_raw_parts(item, size), last) {
            if kept != index {
               ptr::copy_nonoverlapping(item, base.add(kept * size), size);
            }
            kept += 1;
         } else {
            drop_item(item);
         }
      }
      (*vec).len = kept;
      len - kept
   }
}

fn append_plugin_actions(
   syms: &MenuSymbols,
   vec: *mut RawMenuVec,
   message_id: u64,
   channel_id: u64,
) {
   let actions: Vec<ActionMeta> = ACTIONS
      .read()
      .map_or_else(|_| Vec::new(), |guard| guard.clone());
   if actions.is_empty() {
      return;
   }

   let visible: Vec<&ActionMeta> = actions
      .iter()
      .filter(|action| action.parent.is_none())
      .filter(|action| {
         if !action.has_visible {
            return true;
         }
         match action.owner {
            Owner::Wasm { action, .. } => {
               phoenix_runtime::wasm_action_visible(
                  action,
                  &message_json(message_id, channel_id),
               )
            },
            Owner::Tab(_) => true,
            Owner::Js => {
               phoenix_runtime::engine().is_none_or(|engine| {
                  crate::js::ui::check_action_visible(&engine, action.id, message_id, channel_id)
               })
            },
         }
      })
      .collect();
   if visible.is_empty() {
      return;
   }

   // Push a native separator first if the menu already has Discord's own items.
   // SAFETY: `vec` is the live `Vec<MenuItem>` just returned by `orig_build`.
   let has_existing = unsafe { (*vec).len > 0 };
   if has_existing && let Some(tag) = syms.separator_tag {
      let mut sep = RawMenuItem::zeroed();
      sep.put(0, tag);
      // SAFETY: `vec_push` copies one `MenuItem`, which fits `sep`.
      unsafe { (syms.vec_push)(vec, &raw mut sep) };
   }

   for action in visible {
      let mut children = actions
         .iter()
         .filter(|child| child.parent == Some(action.id))
         .peekable();
      let items: Vec<RawMenuItem> = if children.peek().is_none() {
         action_item(syms, action, message_id, channel_id)
            .into_iter()
            .collect()
      } else if let Some(item) = syms
         .submenu
         .and_then(|submenu| submenu_item(syms, &submenu, action, message_id, channel_id))
      {
         vec![item]
      } else {
         // Without one of Discord's submenus to copy, the children go flat.
         children
            .filter_map(|child| action_item(syms, child, message_id, channel_id))
            .collect()
      };
      for mut item in items {
         // SAFETY: `vec_push` copies one `MenuItem`, which fits `item`.
         unsafe { (syms.vec_push)(vec, &raw mut item) };
      }
   }
}

/// Fills in the props, id, icon and danger color of `item`, whose variant
/// fields are set.
fn finish_item(
   syms: &MenuSymbols,
   item: RawMenuItem,
   props: usize,
   action: &ActionMeta,
) -> RawMenuItem {
   // Discord's own submenu rows carry no icon, so a child without one gets
   // none rather than the puzzle piece top-level rows fall back to.
   let icon = match (&action.icon, action.parent) {
      (None, Some(_)) => None,
      (icon, _) => map_icon(icon.as_deref()),
   };
   let id = format!("sunbird-msg-action-{}", action.id);
   dress_item(syms, item, props, &action.label, &id, icon, action.danger)
}

/// Gives `item` its props, `id`, `icon` and danger color.
fn dress_item(
   syms: &MenuSymbols,
   mut item: RawMenuItem,
   props: usize,
   label: &str,
   id: &str,
   icon: Option<u16>,
   danger: bool,
) -> RawMenuItem {
   let label_ss = SharedString::from_str(label);
   let id_str = gpui::intern_str(id);
   // SAFETY: `props_new` fills `props_size` bytes at `props`, inside the item;
   // the builders take the item by value and return it through buffers that
   // fit it.
   unsafe {
      (syms.props_new)(item.as_mut_ptr().add(props), &raw const label_ss, 0, 0);

      let mut next = RawMenuItem::zeroed();
      (syms.with_id)(&raw mut next, &raw mut item, id_str.as_ptr(), id_str.len());
      let mut item = next;

      if let Some(icon_id) = icon {
         let mut next = RawMenuItem::zeroed();
         (syms.with_icon)(&raw mut next, &raw mut item, icon_id);
         item = next;
      }

      if danger
         && let Some(with_color) = syms.with_color
      {
         let mut next = RawMenuItem::zeroed();
         with_color(&raw mut next, &raw mut item, 2);
         item = next;
      }
      item
   }
}

/// A native `MenuItem::Action` with our `Rc<dyn Fn>` click handler, at the
/// offsets `sigs` decoded.
fn action_item(
   syms: &MenuSymbols,
   action: &ActionMeta,
   message: u64,
   channel: u64,
) -> Option<RawMenuItem> {
   let item = clickable_item(syms, PendingClick::Message {
      action: action.id,
      message,
      channel,
   })?;
   Some(finish_item(syms, item, syms.layout.props, action))
}

/// A bare `MenuItem::Action` whose click runs `click`.
fn clickable_item(syms: &MenuSymbols, click: PendingClick) -> Option<RawMenuItem> {
   let token = register_click(click);
   let rc_ptr = gpui::alloc_rc_u64(token)
      .or_else(|| (!crate::X86_CODE).then(|| gpui::pinned_rc_u64(token)))?;
   let at = &syms.layout;
   let mut item = RawMenuItem::zeroed();
   item.put(0, at.action_tag);
   item.put(at.on_click_tag, 0u64);
   item.put(at.on_click, rc_ptr);
   item.put(at.on_click + 8, &raw const MENU_ACTION_VTBL);
   Some(item)
}

/// Appends a separator and a row per chat action in `rows` to the chat menu
/// `vec`, each pressed on `chat`.
pub fn append_chat_rows(vec: *mut RawMenuVec, rows: &[crate::chat_menu::Row], chat: ChatTarget) {
   let Some(syms) = MENU_SYMS.get() else {
      return;
   };
   if rows.is_empty() || vec.is_null() {
      return;
   }
   if let Some(tag) = syms.separator_tag {
      let mut sep = RawMenuItem::zeroed();
      sep.put(0, tag);
      // SAFETY: `vec` is the menu's live `Vec<MenuItem>`, and `vec_push`
      // copies one `MenuItem`, which fits `sep`.
      unsafe { (syms.vec_push)(vec, &raw mut sep) };
   }
   for row in rows {
      let Some(item) = clickable_item(syms, PendingClick::Chat {
         action: row.id,
         chat,
      }) else {
         continue;
      };
      let id = format!("sunbird-chat-action-{}", row.id);
      // A row without an icon stays bare rather than taking the puzzle piece.
      let icon = row.icon.as_deref().and_then(|icon| map_icon(Some(icon)));
      let mut item = dress_item(
         syms,
         item,
         syms.layout.props,
         &row.label,
         &id,
         icon,
         row.danger,
      );
      // SAFETY: as above, for `item`.
      unsafe { (syms.vec_push)(vec, &raw mut item) };
   }
}

/// Whether the message menu's item code, which chat menus build their rows
/// with, was found.
pub fn builds_items() -> bool {
   MENU_SYMS.get().is_some()
}

/// The layout plugin submenus copy, with [`SUBMENU_VTBL`] set up for it.
fn submenu(ix: &crate::located::LazyIndex<'_>) -> Option<SubmenuLayout> {
   let layout = crate::located::SUBMENU
      .get(ix)
      .inspect_err(|err| log::warn!("desktop context menu: {err}, submenus show inline"))
      .ok()?;
   let build = build_submenu as *const () as usize;
   let Some(call) = (if crate::X86_CODE {
      Some(build)
   } else {
      phoenix_hook::image::sret_callee(build)
   }) else {
      log::warn!("desktop context menu: no memory for the submenu thunk, submenus show inline");
      return None;
   };
   let call = ptr::with_exposed_provenance::<c_void>(call);
   SUBMENU_VTBL.get_or_init(|| {
      RcFnVtbl {
         drop_in_place: ptr::null(),
         size: size_of::<u64>(),
         align: align_of::<u64>(),
         call_once: call,
         call_mut: call,
         call,
         extra: ptr::null(),
      }
   });
   Some(layout)
}

/// A native submenu whose builder lists `action`'s children when it opens.
fn submenu_item(
   syms: &MenuSymbols,
   submenu: &SubmenuLayout,
   action: &ActionMeta,
   message: u64,
   channel: u64,
) -> Option<RawMenuItem> {
   let vtbl = SUBMENU_VTBL.get()?;
   if submenu.props_size != syms.layout.props_size {
      return None;
   }
   let token = SUBMENUS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(PendingSubmenu {
         parent: action.id,
         message,
         channel,
      });
   let rc_ptr = gpui::alloc_rc_u64(token)
      .or_else(|| (!crate::X86_CODE).then(|| gpui::pinned_rc_u64(token)))?;
   let mut item = RawMenuItem::zeroed();
   item.put(0, submenu.tag);
   item.put(submenu.builder, rc_ptr);
   item.put(submenu.builder + 8, ptr::from_ref(vtbl));
   item.put(submenu.kind, submenu.kind_value);
   Some(finish_item(syms, item, submenu.props, action))
}

/// A plugin submenu's builder, `fn(&self) -> Vec<MenuItem>`, which Discord
/// runs when the submenu opens.
unsafe extern "C" fn build_submenu(out: *mut RawMenuVec, data: *const u64) -> *mut RawMenuVec {
   if out.is_null() {
      return out;
   }
   // SAFETY: Discord passes the return slot, written before anything else.
   unsafe {
      out.write(RawMenuVec {
         cap: 0,
         ptr: ptr::without_provenance_mut(align_of::<u64>()),
         len: 0,
      });
   }
   let _ = std::panic::catch_unwind(|| {
      let (Some(syms), false) = (MENU_SYMS.get(), data.is_null()) else {
         return;
      };
      // SAFETY: `data` points to the token `alloc_rc_u64` stored.
      let token = unsafe { ptr::read_unaligned(data) };
      let Some(pending) = SUBMENUS
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .map
         .get(&token)
         .copied()
      else {
         return;
      };
      let actions: Vec<ActionMeta> = ACTIONS
         .read()
         .map_or_else(|_| Vec::new(), |guard| guard.clone());
      for child in actions
         .iter()
         .filter(|child| child.parent == Some(pending.parent))
      {
         if let Some(mut item) = action_item(syms, child, pending.message, pending.channel) {
            // SAFETY: `out` is the empty `Vec<MenuItem>` written above, grown
            // by Discord's own push.
            unsafe { (syms.vec_push)(out, &raw mut item) };
         }
      }
   });
   out
}

/// `MessageContextMenu` on macOS, arm64
/// ([`phoenix_sigs::locate::menu::message_context_menu`]).
///
/// The builder takes `x0` input, `x1` the context the item constructors take,
/// `x2`..`x5` and `d0`, and returns `Vec<MenuItem>` through `x8`, which a
/// Rust `extern "C"` function returning a 24-byte struct does too, so the
/// detour is native. The item constructors take their result slot in `x8`
/// and are called through `image::sret_caller` thunks, so
/// [`append_plugin_actions`] calls them the x86 way.
#[cfg(arm64_desktop)]
mod arm64 {
   use std::{
      ffi::c_void,
      sync::{
         OnceLock,
         atomic::Ordering,
      },
   };

   use phoenix_hook::image::{
      Image,
      sret_caller,
   };

   use super::{
      ACTIVE_COUNT,
      HIDING,
      MENU_SYMS,
      MenuSymbols,
      RawMenuVec,
      append_plugin_actions,
   };

   type BuildFn = unsafe extern "C" fn(
      input: *const c_void,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
   ) -> RawMenuVec;

   static ORIG: OnceLock<BuildFn> = OnceLock::new();
   static IDS: OnceLock<(usize, usize, usize)> = OnceLock::new();

   /// Discord ids are snowflakes: a millisecond timestamp past 2015 in the top
   /// 42 bits, so anything far smaller or in the future isn't one.
   fn snowflake(value: u64) -> bool {
      (1 << 32..1 << 63).contains(&value)
   }

   pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let menu = match crate::located::MESSAGE_CONTEXT_MENU.get(ix) {
         Ok(menu) => menu,
         Err(err) => {
            log::warn!("desktop context menu: {err}, skipping");
            return;
         },
      };
      let thunks = (
         sret_caller(menu.props_new),
         sret_caller(menu.with_id),
         sret_caller(menu.with_icon),
      );
      let (Some(props_new), Some(with_id), Some(with_icon)) = thunks else {
         log::warn!("desktop context menu: no memory for the constructor thunks");
         return;
      };
      // SAFETY: runs from `prepare` before Discord's threads; `detour` has the
      // builder's arm64 signature.
      let Some(orig) = (unsafe {
         crate::hook::<BuildFn>(
            image,
            menu.build_fn,
            detour as *const () as usize,
            "desktop context menu: hook failed",
         )
      }) else {
         return;
      };
      let _ = ORIG.set(orig);
      // SAFETY: the thunks take the constructors' arguments the x86 way, result
      // slot first, and `vec_push` is plain.
      let mut syms = unsafe {
         MenuSymbols {
            orig_build:        None,
            msg_ptr_offset:    0,
            msg_id_offset:     menu.message_id_offset,
            channel_id_offset: menu.channel_id_offset,
            props_new:         std::mem::transmute::<usize, super::PropsNewFn>(props_new),
            with_id:           std::mem::transmute::<usize, super::WithIdFn>(with_id),
            with_icon:         std::mem::transmute::<usize, super::WithIconFn>(with_icon),
            with_color:        menu
               .with_color
               .and_then(sret_caller)
               .map(|func| std::mem::transmute::<usize, super::WithColorFn>(func)),
            vec_push:          std::mem::transmute::<usize, super::VecPushFn>(menu.vec_push),
            separator_tag:     menu.separator_tag,
            layout:            menu.layout,
            id_offset:         None,
            submenu:           super::submenu(ix),
            item_drop:         super::item_drop(ix),
         }
      };
      syms.id_offset = super::inline_id_offset(&syms);
      let _ = MENU_SYMS.set(syms);
      let _ = IDS.set((menu.message_id_offset, menu.channel_id_offset, menu.message));
      log::info!("desktop context menu: hooked MessageContextMenu {menu:x?}");
   }

   unsafe extern "C" fn detour(
      input: *const c_void,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
   ) -> RawMenuVec {
      let orig = *ORIG.get().expect("the detour only runs once ORIG is set");
      let active = ACTIVE_COUNT.load(Ordering::Acquire) > 0;
      let hiding = HIDING.load(Ordering::Acquire);
      let wanted = active || hiding || crate::double_click::pending();
      // The input is consumed by the builder, so its ids are read first.
      let ids = match (IDS.get(), input.is_null(), wanted) {
         (Some(&(id_at, channel_at, message_at)), false, true) => {
            // SAFETY: `input` is the live `MessageContextMenu` input, whose
            // ids and `&Message` the builder loads from these offsets.
            let (id, channel, message) = unsafe {
               (
                  input.byte_add(id_at).cast::<u64>().read_unaligned(),
                  input.byte_add(channel_at).cast::<u64>().read_unaligned(),
                  input
                     .byte_add(message_at)
                     .cast::<*const u8>()
                     .read_unaligned(),
               )
            };
            if (active || hiding) && snowflake(id) && !message.is_null() {
               // SAFETY: the input holds the live `&Message` the menu is for.
               unsafe { super::remember_message(message, id) };
            }
            (snowflake(id) && snowflake(channel)).then_some((id, channel))
         },
         _ => None,
      };
      // SAFETY: forwards every register to the original builder.
      let mut out = unsafe { orig(input, a1, a2, a3, a4, a5, a6, a7, f0, f1, f2, f3) };
      if let (Some((message, channel)), Some(syms)) = (ids, MENU_SYMS.get()) {
         if let Some(press) = crate::double_click::take_press(message)
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
               super::press_item(syms, &raw mut out, &press.item, press.window, press.app)
            }))
            .unwrap_or(false)
         {
            crate::double_click::pressed(message);
            return out;
         }
         if crate::double_click::hidden(message) {
            out.len = 0;
            return out;
         }
         if hiding {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
               super::hide_items(syms, &raw mut out, message, channel);
            }));
         }
         if active {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
               append_plugin_actions(syms, &raw mut out, message, channel);
            }));
         }
      }
      out
   }
}

/// Finds where `with_id` stores a short id by giving one to a blank action
/// item. The id moves with the item's variant.
fn inline_id_offset(syms: &MenuSymbols) -> Option<usize> {
   const PROBE: &[u8] = b"zq";
   let mut blank = RawMenuItem::zeroed();
   blank.put(0, syms.layout.action_tag);
   let mut named = RawMenuItem::zeroed();
   // SAFETY: `with_id` reads one item and writes one into buffers that fit
   // it. A two-byte id stays inline, so `named` owns nothing to free.
   unsafe { (syms.with_id)(&raw mut named, &raw mut blank, PROBE.as_ptr(), PROBE.len()) };
   // SAFETY: `named` is `SCRATCH_CAP` bytes, which `layout.size` fits.
   let bytes = unsafe { std::slice::from_raw_parts(named.as_mut_ptr(), syms.layout.size) };
   bytes
      .windows(PROBE.len() + 1)
      .position(|window| window[0] as usize == PROBE.len() && &window[1..] == PROBE)
}

/// Runs the click handler of the item with id `id` in the menu `vec`, with
/// the click's window and app, and empties the menu so it never shows.
/// Whether it pressed.
fn press_item(
   syms: &MenuSymbols,
   vec: *mut RawMenuVec,
   id: &str,
   window: *mut c_void,
   app: *mut c_void,
) -> bool {
   type CallFn = unsafe extern "C" fn(*const u8, *const u8, *mut c_void, *mut c_void);

   let (Some(id_at), Ok(len)) = (syms.id_offset, u8::try_from(id.len())) else {
      return false;
   };
   let at = &syms.layout;
   // SAFETY: `vec` is the `Vec<MenuItem>` the builder just returned, items
   // `at.size` bytes apart.
   let items = unsafe { std::slice::from_raw_parts((*vec).ptr.cast::<u8>(), (*vec).len * at.size) };
   let Some(item) = items.chunks_exact(at.size).find(|item| {
      item.get(id_at) == Some(&len)
         && item.get(id_at + 1..id_at + 1 + id.len()) == Some(id.as_bytes())
   }) else {
      log::warn!("double click: the menu has no {id:?}");
      return false;
   };
   let word = |offset: usize| {
      item.get(offset..offset + 8).map_or(0, |bytes| {
         usize::from_le_bytes(bytes.try_into().unwrap_or_default())
      })
   };
   let (rc, vtbl) = (word(at.on_click), word(at.on_click + 8) as *const RcFnVtbl);
   if word(0) as u64 != at.action_tag || word(at.on_click_tag) != 0 || rc == 0 || vtbl.is_null() {
      return false;
   }
   // The handler takes the app behind one more pointer than the builder gets
   // it, and no event. Passing the builder's app directly segfaults.
   let mut app = app;
   // SAFETY: an `Rc<dyn Fn>` Discord built, whose value follows the two counts
   // at the vtable's alignment.
   unsafe {
      let align = (*vtbl).align.max(1);
      let value = (rc + 16usize.div_ceil(align) * align) as *const u8;
      let call = std::mem::transmute::<*const c_void, CallFn>((*vtbl).call);
      call(value, ptr::null(), window, (&raw mut app).cast());
   }
   // Discord already draws the menu it is building, so a press alone left it
   // open for a moment. An empty menu draws nothing.
   // ponytail: leaks the items (their handlers and labels), a few hundred
   // bytes per double click; drop them through Discord's `Vec<MenuItem>` drop
   // if that ever matters.
   // SAFETY: `vec` is the builder's `Vec<MenuItem>`, whose items stay allocated.
   unsafe { (*vec).len = 0 };
   true
}

#[cfg(test)]
mod tests {
   use std::cell::RefCell;

   use super::*;

   const SIZE: usize = 0x40;
   const MARK: usize = 0x38;

   thread_local! {
      static DROPPED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
   }

   unsafe extern "C" fn record(item: *mut u8) {
      // SAFETY: the test's items are `SIZE` bytes.
      let mark = unsafe { *item.add(MARK) };
      DROPPED.with_borrow_mut(|dropped| dropped.push(mark));
   }

   unsafe extern "C" fn unused() -> *mut u8 {
      unreachable!()
   }

   fn syms() -> MenuSymbols {
      // SAFETY: `drop_hidden` never calls the constructors.
      unsafe {
         MenuSymbols {
            orig_build:        None,
            msg_ptr_offset:    0,
            msg_id_offset:     0,
            channel_id_offset: 0,
            props_new:         std::mem::transmute::<*const (), PropsNewFn>(unused as *const ()),
            with_id:           std::mem::transmute::<*const (), WithIdFn>(unused as *const ()),
            with_icon:         std::mem::transmute::<*const (), WithIconFn>(unused as *const ()),
            with_color:        None,
            vec_push:          std::mem::transmute::<*const (), VecPushFn>(unused as *const ()),
            separator_tag:     Some(4),
            layout:            MenuLayout {
               size:         SIZE,
               props:        0x10,
               props_size:   0x20,
               action_tag:   2,
               on_click:     0x8,
               on_click_tag: 0,
            },
            id_offset:         Some(0x14),
            submenu:           Some(SubmenuLayout {
               tag:        1,
               builder:    8,
               kind:       0x10,
               kind_value: 2,
               props:      0x18,
               props_size: 0x20,
            }),
            item_drop:         Some(record),
         }
      }
   }

   /// An item tagged `tag` with id `id`, `mark` telling it apart.
   fn item(tag: u64, id: &str, mark: u8) -> [u8; SIZE] {
      let mut item = [0; SIZE];
      item[..8].copy_from_slice(&tag.to_le_bytes());
      let at = if tag == 1 { 0x1C } else { 0x14 };
      item[at] = u8::try_from(id.len()).unwrap();
      item[at + 1..at + 1 + id.len()].copy_from_slice(id.as_bytes());
      item[MARK] = mark;
      item
   }

   fn marks(items: &[[u8; SIZE]], hidden: &[&str]) -> Vec<u8> {
      let mut items = items.to_vec();
      let mut vec = RawMenuVec {
         cap: items.len(),
         ptr: items.as_mut_ptr().cast(),
         len: items.len(),
      };
      let hidden = hidden.iter().map(|&id| id.to_owned()).collect::<Vec<_>>();
      drop_hidden(&syms(), &raw mut vec, &hidden);
      items[..vec.len].iter().map(|item| item[MARK]).collect()
   }

   #[test]
   fn hidden_items_and_their_separators_drop() {
      let items = [
         item(2, "copy", 1),
         item(4, "", 2),
         item(2, "edit", 3),
         item(4, "", 4),
         item(1, "reminder", 5),
         item(2, "copy-id", 6),
         item(4, "", 7),
         item(2, "delete", 8),
      ];
      assert_eq!(marks(&items, &["edit", "reminder", "delete"]), [1, 2, 6]);
      assert_eq!(DROPPED.take(), [3, 5, 8, 4, 7]);
   }

   #[test]
   fn nothing_hidden_keeps_every_item() {
      let items = [item(4, "", 1), item(2, "reply", 2), item(4, "", 3)];
      assert_eq!(marks(&items, &["edit"]), [1, 2, 3]);
      assert_eq!(DROPPED.take(), [0_u8; 0]);
   }
}
