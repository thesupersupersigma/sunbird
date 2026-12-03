//! `ui.add-message-action` and `ui.choose`: wasm plugins' rows in the
//! message long-press menu, and pickers.

use std::sync::{
   Arc,
   Mutex,
   Weak,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use futures::channel::oneshot;
use serde_json::Value as Json;
use wasmtime::component::{
   Accessor,
   HasSelf,
   Resource,
};

use crate::{
   ChoiceSpec,
   Gesture,
   IconSpec,
   MessageGate,
   TapModifiers,
   WasmAction,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      entities::{
         Doc,
         Lease,
      },
      imports::{
         Mounted,
         icon_uri,
         next_id,
         refusal,
      },
      lock,
      session::Session,
   },
};

struct Registration {
   action:  WasmAction,
   session: Weak<Session>,
   tag:     u32,
   /// A hover bar button rather than a menu row.
   hover:   bool,
}

static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

/// A plugin's row, which it takes down when dropped.
pub struct Action(WasmAction);

impl Drop for Action {
   fn drop(&mut self) {
      let mut registrations = lock(&REGISTRATIONS);
      let hover = registrations
         .iter()
         .any(|registration| registration.action.id == self.0.id && registration.hover);
      registrations.retain(|registration| registration.action.id != self.0.id);
      drop(registrations);
      if hover {
         let _ = hover_user(false);
      } else if let Some(platform) = crate::platform() {
         platform.action_removed(&self.0);
      }
   }
}

impl ui::HostAction for Guest {
   fn drop(&mut self, action: Resource<Action>) -> wasmtime::Result<()> {
      self.table.delete(action)?;
      Ok(())
   }
}

impl Guest {
   /// `choice` for the platform, refused when its icon is on a host the
   /// plugin has no grant for.
   pub(crate) fn choice(&self, choice: ui::Choice) -> Result<ChoiceSpec, ui::UiError> {
      if choice
         .icon
         .as_ref()
         .and_then(icon_uri)
         .is_some_and(|uri| !self.plugin.permissions.image(uri))
      {
         return Err(ui::UiError::Refused);
      }
      Ok(ChoiceSpec {
         label:  choice.label,
         icon:   choice.icon.map(IconSpec::from),
         danger: choice.danger,
      })
   }

   pub(crate) fn add_action(
      &mut self,
      tag: u32,
      action: ui::MessageAction,
   ) -> Result<Resource<Action>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let action = self.wasm_action(action)?;
      let resource = self
         .table
         .push(Action(action.clone()))
         .map_err(|_| ui::UiError::Failed)?;
      lock(&REGISTRATIONS).push(Registration {
         action: action.clone(),
         session: self.session.clone(),
         tag,
         hover: false,
      });
      platform.action_added(&action);
      Ok(resource)
   }

   /// A button in the message hover bar, which has no submenus.
   pub(crate) fn add_hover(
      &mut self,
      tag: u32,
      action: ui::MessageAction,
   ) -> Result<Resource<Action>, ui::UiError> {
      if !action.children.is_empty() {
         return Err(ui::UiError::Invalid);
      }
      let action = self.wasm_action(action)?;
      hover_user(true).map_err(refusal)?;
      let Ok(resource) = self.table.push(Action(action.clone())) else {
         let _ = hover_user(false);
         return Err(ui::UiError::Failed);
      };
      lock(&REGISTRATIONS).push(Registration {
         action,
         session: self.session.clone(),
         tag,
         hover: true,
      });
      Ok(resource)
   }

   fn wasm_action(&self, action: ui::MessageAction) -> Result<WasmAction, ui::UiError> {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      Ok(WasmAction {
         id:          NEXT.fetch_add(1, Ordering::Relaxed),
         plugin:      self.plugin.name.clone(),
         row:         self.choice(action.row)?,
         priority:    action.priority,
         conditional: action.conditional,
         children:    action
            .children
            .into_iter()
            .map(|child| self.choice(child))
            .collect::<Result<_, _>>()?,
      })
   }

   pub(crate) fn choices(&self, options: Vec<ui::Choice>) -> Result<Vec<ChoiceSpec>, ui::UiError> {
      options
         .into_iter()
         .map(|option| self.choice(option))
         .collect()
   }
}

impl<T: Send> ui::HostWithStore<T> for HasSelf<Guest> {
   async fn choose(
      accessor: &Accessor<T, Self>,
      title: Option<String>,
      message: Option<String>,
      options: Vec<ui::Choice>,
   ) -> Option<u32> {
      // A blocking hook holds up the thread that would draw the chooser, and
      // can't outlast its deadline waiting on the user anyway.
      let (blocking, options) = accessor.with(|mut access| {
         let guest = access.get();
         (guest.blocking, guest.choices(options))
      });
      if blocking {
         return None;
      }
      let options = options.ok()?;
      let platform = crate::platform()?;
      let (tx, rx) = oneshot::channel();
      // The platform waits on the user, so it waits on its own thread.
      std::thread::Builder::new()
         .name("sunbird-wasm-choose".to_owned())
         .spawn(move || {
            let picked = platform
               .choose(title.as_deref(), message.as_deref(), &options)
               .inspect_err(|refused| log::warn!("choose: {:?}", refusal(*refused)))
               .ok()
               .flatten();
            let _ = tx.send(picked);
         })
         .ok()?;
      rx.await.ok().flatten()
   }
}

/// The session and `tag` of action `id`.
fn registered(id: u64) -> Option<(Arc<Session>, u32)> {
   lock(&REGISTRATIONS)
      .iter()
      .find(|registration| registration.action.id == id)
      .and_then(|registration| Some((registration.session.upgrade()?, registration.tag)))
}

#[derive(Clone)]
struct Tap {
   id:       u64,
   session:  Weak<Session>,
   tag:      u32,
   modifier: Option<ui::TapModifier>,
}

static TAPS: Mutex<Vec<Tap>> = Mutex::new(Vec::new());

/// Holds the list while it turns the platform's double taps on, so a last
/// removal racing a first addition can't leave them off.
pub(crate) fn add_tap(
   id: u64,
   session: Weak<Session>,
   tag: u32,
   modifier: Option<ui::TapModifier>,
) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let mut taps = lock(&TAPS);
   if taps.is_empty() {
      platform.double_taps(true).map_err(refusal)?;
   }
   taps.push(Tap {
      id,
      session,
      tag,
      modifier,
   });
   drop(taps);
   Ok(())
}

pub(crate) fn remove_tap(id: u64) {
   let mut taps = lock(&TAPS);
   taps.retain(|tap| tap.id != id);
   if taps.is_empty()
      && let Some(platform) = crate::platform()
   {
      let _ = platform.double_taps(false);
   }
}

#[must_use]
pub fn double_tapped(message: &str, modifiers: Option<TapModifiers>) -> Option<Gesture> {
   let taps = lock(&TAPS).clone();
   let lease = lease_of(message);
   let gesture = taps.into_iter().find_map(|tap| {
      if !accepts_modifier(tap.modifier, modifiers) {
         return None;
      }
      let session = tap.session.upgrade()?;
      let root = lease.root();
      session
         .blocking(async |accessor, exports| {
            let Some(handler) = exports.ui.as_ref() else {
               return Ok(None);
            };
            let message = accessor.with(|mut access| access.get().table.push(root))?;
            let borrowed = Resource::new_borrow(message.rep());
            let gesture = handler
               .call_double_tapped(accessor, tap.tag, borrowed)
               .await;
            accessor.with(|mut access| access.get().table.delete(message))?;
            gesture
         })
         .flatten()
   });
   lease.end();
   gesture.map(|gesture| {
      match gesture {
         ui::Gesture::Reply => Gesture::Reply,
         ui::Gesture::Edit => Gesture::Edit,
      }
   })
}

const fn accepts_modifier(required: Option<ui::TapModifier>, held: Option<TapModifiers>) -> bool {
   match (required, held) {
      (Some(ui::TapModifier::Ctrl), Some(held)) => held.ctrl,
      (Some(ui::TapModifier::Shift), Some(held)) => held.shift,
      _ => true,
   }
}

/// A plugin asking which of Discord's message menu rows to hide.
#[derive(Clone)]
struct ItemFilter {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
}

static ITEM_FILTERS: Mutex<Vec<ItemFilter>> = Mutex::new(Vec::new());

/// Holds the list while it turns the platform's hiding on, like [`add_tap`].
pub(crate) fn add_item_filter(
   id: u64,
   session: Weak<Session>,
   tag: u32,
) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let mut filters = lock(&ITEM_FILTERS);
   if filters.is_empty() {
      platform.hide_message_items(true).map_err(refusal)?;
   }
   filters.push(ItemFilter { id, session, tag });
   drop(filters);
   Ok(())
}

pub(crate) fn remove_item_filter(id: u64) {
   let mut filters = lock(&ITEM_FILTERS);
   filters.retain(|filter| filter.id != id);
   if filters.is_empty()
      && let Some(platform) = crate::platform()
   {
      let _ = platform.hide_message_items(false);
   }
}

/// Every id the plugins hide from `message`'s menu.
#[must_use]
pub fn hidden_items(message: &str) -> Vec<String> {
   let filters = lock(&ITEM_FILTERS).clone();
   let lease = lease_of(message);
   let mut hidden = Vec::new();
   for filter in filters {
      let Some(session) = filter.session.upgrade() else {
         continue;
      };
      let root = lease.root();
      let ids = session.blocking(async |accessor, exports| {
         let Some(handler) = exports.message_items.as_ref() else {
            return Ok(Vec::new());
         };
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let ids = handler
            .call_hidden_items(accessor, filter.tag, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         ids
      });
      hidden.extend(ids.unwrap_or_default());
   }
   lease.end();
   hidden
}

fn lease_of(message: &str) -> Lease {
   let parsed = serde_json::from_str::<Json>(message).unwrap_or(Json::Null);
   Lease::new(&Doc::shared(parsed), false)
}

#[must_use]
pub fn visible(id: u64, message: &str) -> bool {
   let Some((session, tag)) = registered(id) else {
      return false;
   };
   let lease = lease_of(message);
   let shown = asks_visible(&session, tag, &lease);
   lease.end();
   shown
}

/// `action-visible` for `tag` on the message `lease` holds.
fn asks_visible(session: &Arc<Session>, tag: u32, lease: &Lease) -> bool {
   let root = lease.root();
   session
      .blocking(async |accessor, exports| {
         let Some(handler) = exports.ui.as_ref() else {
            return Ok(false);
         };
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let shown = handler.call_action_visible(accessor, tag, borrowed).await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         shown
      })
      .unwrap_or(false)
}

/// Plugins leaving Discord's hover bar buttons out where their tag's
/// `action-visible` says so.
struct Hider {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
}

static HIDERS: Mutex<Vec<Hider>> = Mutex::new(Vec::new());
/// Hover bar buttons and hiders, the platform's part of the bar on while any
/// is.
static HOVER_USERS: Mutex<usize> = Mutex::new(0);

/// Counts one more or one fewer user of the hover bar, holding the count
/// while it turns the platform's part on or off, like [`add_tap`].
fn hover_user(on: bool) -> Result<(), crate::UiRefusal> {
   let platform = crate::platform().ok_or(crate::UiRefusal::NotOnThisPlatform)?;
   let mut users = lock(&HOVER_USERS);
   if on {
      if *users == 0 {
         platform.hover_bar(true)?;
      }
      *users += 1;
   } else {
      *users = users.saturating_sub(1);
      if *users == 0 {
         let _ = platform.hover_bar(false);
      }
   }
   drop(users);
   Ok(())
}

pub(crate) fn add_hider(id: u64, session: Weak<Session>, tag: u32) -> Result<(), ui::UiError> {
   hover_user(true).map_err(refusal)?;
   lock(&HIDERS).push(Hider { id, session, tag });
   Ok(())
}

pub(crate) fn remove_hider(id: u64) {
   let mut hiders = lock(&HIDERS);
   let before = hiders.len();
   hiders.retain(|hider| hider.id != id);
   let gone = hiders.len() != before;
   drop(hiders);
   if gone {
      let _ = hover_user(false);
   }
}

/// What the plugins put in the hover bar of `message`, asking each in turn.
#[must_use]
pub fn hover(message: &str) -> crate::Hover {
   let hiders = lock(&HIDERS)
      .iter()
      .map(|hider| (hider.session.clone(), hider.tag))
      .collect::<Vec<_>>();
   let mut buttons = lock(&REGISTRATIONS)
      .iter()
      .filter(|registration| registration.hover)
      .map(|registration| {
         (
            registration.action.clone(),
            registration.session.clone(),
            registration.tag,
         )
      })
      .collect::<Vec<_>>();
   buttons.sort_by_key(|(action, ..)| (action.priority, action.id));
   let lease = lease_of(message);
   let asks = |session: &Weak<Session>, tag| {
      session
         .upgrade()
         .is_some_and(|session| asks_visible(&session, tag, &lease))
   };
   let hover = crate::Hover {
      hide:    hiders.iter().any(|(session, tag)| asks(session, *tag)),
      buttons: buttons
         .into_iter()
         .filter(|(action, session, tag)| {
            session.strong_count() > 0 && (!action.conditional || asks(session, *tag))
         })
         .map(|(action, ..)| action)
         .collect(),
   };
   lease.end();
   hover
}

pub fn press(id: u64, child: Option<u32>, message: &str) {
   if let Some((session, tag)) = registered(id) {
      run_message_action(&session, tag, child, message);
   }
}

/// `on-message-action` from `session`'s plugin for `tag`, run on its own
/// thread.
fn run_message_action(session: &Arc<Session>, tag: u32, child: Option<u32>, message: &str) {
   let lease = lease_of(message);
   session.run(Box::new(move |accessor, instance| {
      Box::pin(async move {
         let Some(handler) = instance.ui.as_ref() else {
            return Ok(());
         };
         let root = lease.root();
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let pressed = handler
            .call_on_message_action(accessor, tag, child, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         lease.end();
         pressed
      })
   }));
}

/// A plugin's `ui.skip-edit-last` or `ui.add-edited-click`, answered per
/// message through `action-visible` with its tag.
#[derive(Clone)]
struct Gate {
   id:      u64,
   kind:    MessageGate,
   session: Weak<Session>,
   tag:     u32,
}

static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

/// Holds the list while it turns the platform's gate on, like [`add_tap`].
fn register_gate(
   id: u64,
   kind: MessageGate,
   session: Weak<Session>,
   tag: u32,
) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let mut gates = lock(&GATES);
   if !gates.iter().any(|gate| gate.kind == kind) {
      platform.message_gate(kind, true).map_err(refusal)?;
   }
   gates.push(Gate {
      id,
      kind,
      session,
      tag,
   });
   drop(gates);
   Ok(())
}

impl Guest {
   pub(crate) fn add_gate(
      &mut self,
      kind: MessageGate,
      tag: u32,
   ) -> Result<Resource<Mounted>, ui::UiError> {
      let id = next_id();
      register_gate(id, kind, self.session.clone(), tag)?;
      self.table.push(Mounted::Gate(id)).map_err(|_| {
         remove_gate(id);
         ui::UiError::Failed
      })
   }
}

pub(crate) fn remove_gate(id: u64) {
   let mut gates = lock(&GATES);
   let Some(at) = gates.iter().position(|gate| gate.id == id) else {
      return;
   };
   let kind = gates.remove(at).kind;
   if !gates.iter().any(|gate| gate.kind == kind)
      && let Some(platform) = crate::platform()
   {
      let _ = platform.message_gate(kind, false);
   }
}

#[must_use]
pub fn gated(kind: MessageGate, message: &str) -> Option<u64> {
   let gates = lock(&GATES)
      .iter()
      .filter(|gate| gate.kind == kind)
      .cloned()
      .collect::<Vec<_>>();
   if gates.is_empty() {
      return None;
   }
   let lease = lease_of(message);
   let hit = gates.into_iter().find_map(|gate| {
      let session = gate.session.upgrade()?;
      asks_visible(&session, gate.tag, &lease).then_some(gate.id)
   });
   lease.end();
   hit
}

pub fn press_gate(id: u64, message: &str) {
   let gate = lock(&GATES)
      .iter()
      .find(|gate| gate.id == id)
      .and_then(|gate| Some((gate.session.upgrade()?, gate.tag)));
   if let Some((session, tag)) = gate {
      run_message_action(&session, tag, None, message);
   }
}
