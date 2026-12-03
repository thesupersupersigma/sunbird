//! `ui.add-chat-action`: wasm plugins' rows in the menus of channels,
//! threads, DMs, group DMs and users.

use std::sync::{
   Arc,
   Mutex,
   Weak,
};

use crate::{
   ChatKind,
   ChatTarget,
   WasmChatAction,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      imports::refusal,
      lock,
      session::Session,
   },
};

struct Registration {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
}

static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

impl Guest {
   /// Registers the row under `id`, which [`remove`] takes down.
   pub(crate) fn register_chat_action(
      &self,
      id: u64,
      tag: u32,
      row: ui::Choice,
      conditional: bool,
   ) -> Result<(), ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let action = WasmChatAction {
         id,
         row: self.choice(row)?,
         conditional,
      };
      lock(&REGISTRATIONS).push(Registration {
         id,
         session: self.session.clone(),
         tag,
      });
      platform.chat_action_added(&action).map_err(|refused| {
         lock(&REGISTRATIONS).retain(|registration| registration.id != id);
         refusal(refused)
      })
   }
}

pub(crate) fn remove(id: u64) {
   lock(&REGISTRATIONS).retain(|registration| registration.id != id);
   if let Some(platform) = crate::platform() {
      platform.chat_action_removed(id);
   }
}

fn registered(id: u64) -> Option<(Arc<Session>, u32)> {
   lock(&REGISTRATIONS)
      .iter()
      .find(|registration| registration.id == id)
      .and_then(|registration| Some((registration.session.upgrade()?, registration.tag)))
}

const fn chat_of(chat: ChatTarget) -> ui::Chat {
   ui::Chat {
      kind:    match chat.kind {
         ChatKind::Channel => ui::ChatKind::Channel,
         ChatKind::Thread => ui::ChatKind::Thread,
         ChatKind::Dm => ui::ChatKind::Dm,
         ChatKind::GroupDm => ui::ChatKind::GroupDm,
         ChatKind::User => ui::ChatKind::User,
      },
      channel: chat.channel,
      guild:   chat.guild,
      user:    chat.user,
   }
}

#[must_use]
pub fn visible(id: u64, chat: ChatTarget) -> bool {
   let Some((session, tag)) = registered(id) else {
      return false;
   };
   session
      .blocking(async |accessor, exports| {
         match exports.chat_actions.as_ref() {
            Some(handler) => {
               handler
                  .call_chat_action_visible(accessor, tag, chat_of(chat))
                  .await
            },
            None => Ok(false),
         }
      })
      .unwrap_or(false)
}

pub fn press(id: u64, chat: ChatTarget) {
   let Some((session, tag)) = registered(id) else {
      return;
   };
   session.run(Box::new(move |accessor, exports| {
      Box::pin(async move {
         match exports.chat_actions.as_ref() {
            Some(handler) => {
               handler
                  .call_on_chat_action(accessor, tag, chat_of(chat))
                  .await
            },
            None => Ok(()),
         }
      })
   }));
}
