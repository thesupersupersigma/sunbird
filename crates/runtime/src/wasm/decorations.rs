//! `ui.decorate`: what wasm plugins draw beside Discord's messages, names,
//! channels and server tooltips, asked for per item by the platforms'
//! drawing workers.

use std::sync::{
   Mutex,
   Weak,
   atomic::{
      AtomicU64,
      AtomicUsize,
      Ordering,
   },
};

use wasmtime::component::Resource;

use crate::{
   Decoration,
   Glyph,
   Piece,
   PieceStyle,
   Rendered,
   WasmDecorator,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      lock,
      session::Session,
   },
};

struct Registration {
   decorator: WasmDecorator,
   session:   Weak<Session>,
   tag:       u32,
   /// Answered through `styled-handler.render-styled`.
   styled:    bool,
}

static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());
/// Registrations per [`Decoration`], read on Discord's render paths without
/// the lock.
static COUNTS: [AtomicUsize; 11] = [const { AtomicUsize::new(0) }; 11];

const fn slot(decoration: Decoration) -> usize {
   match decoration {
      Decoration::MessageContent => 0,
      Decoration::MessageHeader => 1,
      Decoration::MemberName => 2,
      Decoration::AuthorName => 3,
      Decoration::ChannelStart => 4,
      Decoration::ChannelEnd => 5,
      Decoration::ServerTooltip => 6,
      Decoration::ProfileSection => 7,
      Decoration::GrayscaleMedia => 8,
      Decoration::GrayscaleAttachments => 9,
      Decoration::CollapseMessages => 10,
   }
}

/// The places `ui.decorate` takes by name, and whether the decorator is
/// styled. Profile sections come through `add-profile-section` instead.
#[must_use]
pub fn named(name: &str) -> Option<(Decoration, bool)> {
   if name == "message-styled" {
      return Some((Decoration::MessageContent, true));
   }
   let decoration = match name {
      "message-content" => Decoration::MessageContent,
      "message-header" => Decoration::MessageHeader,
      "member-name" => Decoration::MemberName,
      "author-name" => Decoration::AuthorName,
      "channel-start" => Decoration::ChannelStart,
      "channel-end" => Decoration::ChannelEnd,
      "server-tooltip" => Decoration::ServerTooltip,
      "grayscale-media" => Decoration::GrayscaleMedia,
      "grayscale-attachments" => Decoration::GrayscaleAttachments,
      "collapse-messages" => Decoration::CollapseMessages,
      _ => return None,
   };
   Some((decoration, false))
}

/// A plugin's registration, which it takes down when dropped.
pub struct Decorator(WasmDecorator);

impl Drop for Decorator {
   fn drop(&mut self) {
      lock(&REGISTRATIONS).retain(|registration| registration.decorator.id != self.0.id);
      COUNTS[slot(self.0.decoration)].fetch_sub(1, Ordering::AcqRel);
      if let Some(platform) = crate::platform() {
         platform.decorator_removed(&self.0);
      }
   }
}

impl Guest {
   pub(crate) fn add_decorator(
      &mut self,
      tag: u32,
      decoration: Decoration,
      styled: bool,
      priority: i32,
      title: String,
   ) -> Result<Resource<Decorator>, ui::UiError> {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      let id = NEXT.fetch_add(1, Ordering::Relaxed);
      let decorator = WasmDecorator {
         id,
         plugin: self.plugin.name.clone(),
         decoration,
         priority,
         title,
      };
      let resource = self
         .table
         .push(Decorator(decorator.clone()))
         .map_err(|_| ui::UiError::Failed)?;
      COUNTS[slot(decorator.decoration)].fetch_add(1, Ordering::AcqRel);
      lock(&REGISTRATIONS).push(Registration {
         decorator: decorator.clone(),
         session: self.session.clone(),
         tag,
         styled,
      });
      if let Some(platform) = crate::platform() {
         platform.decorator_added(&decorator);
      }
      Ok(resource)
   }
}

impl ui::HostDecorator for Guest {
   fn invalidate(&mut self, decorator: Resource<Decorator>, id: Option<u64>) {
      if let Ok(decorator) = self.table.get(&decorator)
         && let Some(platform) = crate::platform()
      {
         platform.redecorate(&decorator.0, id);
      }
   }

   fn drop(&mut self, decorator: Resource<Decorator>) -> wasmtime::Result<()> {
      self.table.delete(decorator)?;
      Ok(())
   }
}

#[must_use]
pub fn active(decoration: Decoration) -> bool {
   COUNTS[slot(decoration)].load(Ordering::Acquire) > 0
}

/// What each plugin decorating at `decoration` draws for `id`, by priority.
#[must_use]
#[expect(
   clippy::needless_collect,
   reason = "plugins may register or drop decorators, so the lock goes before calling them"
)]
pub fn render(decoration: Decoration, id: u64) -> Vec<Rendered> {
   let decorators = lock(&REGISTRATIONS)
      .iter()
      .filter(|registration| registration.decorator.decoration == decoration)
      .map(|registration| registration.decorator.id)
      .collect::<Vec<_>>();
   let mut drawn = decorators
      .into_iter()
      .filter_map(|decorator| render_one(decorator, id))
      .collect::<Vec<_>>();
   drawn.sort_by_key(|rendered| rendered.priority);
   drawn
}

/// What `decorator` draws for `id`, or `None` when it draws nothing or its
/// plugin is busy, stopped or trapped. Plugins may register or drop
/// decorators, so the lock goes before calling them.
#[must_use]
pub fn render_one(decorator: u64, id: u64) -> Option<Rendered> {
   let (session, tag, priority, styled) = lock(&REGISTRATIONS)
      .iter()
      .find(|registration| registration.decorator.id == decorator)
      .map(|registration| {
         (
            registration.session.clone(),
            registration.tag,
            registration.decorator.priority,
            registration.styled,
         )
      })?;
   let session = session.upgrade()?;
   let rendered = if styled {
      let rendered = session.blocking(async |accessor, exports| {
         match exports.styled.as_ref() {
            Some(handler) => handler.call_render_styled(accessor, tag, id).await,
            None => Ok(None),
         }
      })??;
      Rendered {
         priority,
         pieces: rendered.pieces.into_iter().map(Piece::from).collect(),
         tint: None,
         styled: true,
         text_color: rendered.text_color,
         background: rendered.background,
      }
   } else {
      let rendered = session.blocking(async |accessor, exports| {
         match exports.ui.as_ref() {
            Some(handler) => handler.call_render(accessor, tag, id).await,
            None => Ok(None),
         }
      })??;
      Rendered {
         priority,
         pieces: rendered
            .pieces
            .into_iter()
            .map(|piece| {
               Piece {
                  text:       piece.text,
                  color:      piece.color,
                  icons:      piece.icons.into_iter().map(Glyph::from).collect(),
                  background: None,
                  style:      PieceStyle::default(),
               }
            })
            .collect(),
         tint: rendered.tint,
         styled: false,
         text_color: None,
         background: None,
      }
   };
   kept(rendered)
}

/// `rendered` without empty pieces, or `None` when it draws nothing.
fn kept(mut rendered: Rendered) -> Option<Rendered> {
   rendered
      .pieces
      .retain(|piece| !piece.text.is_empty() || !piece.icons.is_empty());
   (!rendered.pieces.is_empty()
      || rendered.tint.is_some()
      || rendered.text_color.is_some()
      || rendered.background.is_some())
   .then_some(rendered)
}

impl From<ui::StyledPiece> for Piece {
   fn from(piece: ui::StyledPiece) -> Self {
      Self {
         text:       piece.text,
         color:      piece.color,
         icons:      Vec::new(),
         background: piece.background,
         style:      PieceStyle {
            bold:      piece.style.contains(ui::PieceStyle::BOLD),
            italic:    piece.style.contains(ui::PieceStyle::ITALIC),
            monospace: piece.style.contains(ui::PieceStyle::MONOSPACE),
         },
      }
   }
}

impl From<ui::Glyph> for Glyph {
   fn from(glyph: ui::Glyph) -> Self {
      let (frames, frame_ms) = match glyph.art {
         ui::GlyphArt::Svg(svg) => (vec![svg], 100),
         ui::GlyphArt::Frames(frames) => (frames.svgs, frames.frame_ms),
      };
      Self {
         frames,
         frame_ms,
         color: glyph.color,
         uri: glyph.uri,
      }
   }
}
