//! Where message edits start, for `ui.skip-edit-last` and
//! `ui.add-edited-click`.
//!
//! The first is the "is this message editable" test the up arrow's "edit last
//! message" runs on each message, the second the "(edited)" marker after a
//! message's text.

use std::collections::HashSet;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Native,
      Op,
   },
   locate::stack_arity,
};

/// The up arrow's pick of the message to edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditLast {
   /// The call to the editable test, `(message, user) -> bool`, in the
   /// "last editable message" query's find closure, made on each message
   /// newest first until one answers true.
   pub site:    usize,
   /// Where the message id sits past the pointer the test gets.
   pub message: usize,
}

/// The "(edited)" marker's two placements, both returning the marker node
/// they name `message-edited-{id}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditedMarker {
   /// `(node: Option<node>, message) -> Option<node>`, naming the marker after
   /// the message's text.
   pub name:      usize,
   /// The message body's call naming its own marker, `(node, &id) -> node`.
   pub body_site: usize,
}

/// The chat host's file. Its `last_editable_message` method locks the host,
/// runs the query and reads the id off the message it returns.
const HOST: &str = "chat_host.rs";
/// That method and the functions between the query and its find closure (a
/// chained reverse iterator) are a few dozen bytes each.
const THUNK: usize = 0x400;
/// The find closure sits three calls below the query on 2383.
const DEPTH: usize = 3;
/// The editable test only reads fields of the message.
const LEAF: usize = 0x100;
/// Steps around a call within which its argument is set up or its answer
/// read.
const NEAR: usize = 4;
const MARKER: &[u8] = b"message-edited-";
/// The marker naming function is a couple hundred bytes, the body thousands.
const NAMER: usize = 0x200;

/// The query's call to the editable test, found below the chat host's
/// `last_editable_message`.
///
/// That method, a small function of the host's file, calls the query and reads
/// the id off the message it returns. The query walks a channel's messages
/// newest first through a find closure, which passes the message to a small
/// leaf test in the first argument register and returns that message when it
/// answers true.
pub fn edit_last(ix: &Index<'_>) -> Found<EditLast> {
   let message = ix.isa.arg(0).ok_or("no first argument register")?;
   let methods = ix.source(HOST);
   if methods.is_empty() {
      return Err(format!("nothing references {HOST}"));
   }
   let mut found = Vec::new();
   for method in methods.iter().filter(|f| f.size() <= THUNK) {
      let steps = method.steps();
      for (at, step) in steps.iter().enumerate() {
         let Op::Call(query) = step.op else {
            continue;
         };
         let Some(id) = returned_field(ix, &steps[at + 1..]) else {
            continue;
         };
         found.extend(
            finds_below(ix, query, message)
               .into_iter()
               .map(|site| EditLast { site, message: id }),
         );
      }
   }
   found.sort_unstable_by_key(|pick| pick.site);
   found.dedup();
   match found[..] {
      [pick] => Ok(pick),
      _ => Err(format!("edit last message test matched {found:x?}")),
   }
}

/// The offset of the first 8-byte field `steps` read off a call's returned
/// pointer, before the next call or anything else writes the return register.
fn returned_field(ix: &Index<'_>, steps: &[crate::index::Step]) -> Option<usize> {
   let ret = ix.isa.ret();
   for step in steps.iter().take(NEAR) {
      match step.op {
         Op::Load {
            base,
            offset,
            size: 8,
            ..
         } if base == ret && offset > 0 => return Some(offset.unsigned_abs()),
         Op::Call(_) | Op::Jump(_) | Op::Ret => return None,
         _ if step.writes & 1 << ret != 0 => return None,
         _ => {},
      }
   }
   None
}

/// The find closures' test calls within [`DEPTH`] small calls below `query`.
fn finds_below(ix: &Index<'_>, query: usize, message: crate::index::Reg) -> Vec<usize> {
   let mut seen = HashSet::new();
   let mut level = ix.func(query).into_iter().collect::<Vec<_>>();
   let mut sites = Vec::new();
   for depth in 0..=DEPTH {
      let mut next = Vec::new();
      for func in level {
         if func.size() > THUNK || !seen.insert(func.start) {
            continue;
         }
         sites.extend(find_calls(ix, func, message));
         if depth < DEPTH {
            next.extend(func.calls().into_iter().filter_map(|callee| ix.func(callee).ok()));
         }
      }
      level = next;
   }
   sites
}

/// Each call in `func` to a leaf test of the message in a callee-saved
/// register, whose answer conditionally moves into the return register: a
/// find closure handing back the message the test took.
fn find_calls(ix: &Index<'_>, func: Func<'_>, message: crate::index::Reg) -> Vec<usize> {
   use iced_x86::Mnemonic;
   let ret = ix.isa.ret();
   let steps = func.steps();
   let mut sites = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Call(test) = step.op else {
         continue;
      };
      let held = steps[..at].iter().rev().take(NEAR).find_map(|s| {
         match s.op {
            Op::Move { dst, src } if dst == message => Some(src),
            _ => None,
         }
      });
      let Some(held) = held else {
         continue;
      };
      let kept = ix.isa.caller_saved() & 1 << held == 0;
      let picks = steps[at + 1..].iter().take(NEAR).any(|s| {
         s.writes & 1 << ret != 0
            && matches!(
               s.native,
               Native::X86(Mnemonic::Cmovne | Mnemonic::Cmove)
            )
      });
      if kept && picks && is_leaf_test(ix, test, message) {
         sites.push(step.at);
      }
   }
   sites
}

/// Whether `start` is a small function that calls nothing and opens by
/// reading a field of its first argument, like the author it compares.
fn is_leaf_test(ix: &Index<'_>, start: usize, message: crate::index::Reg) -> bool {
   let Some(func) = ix.function(start) else {
      return false;
   };
   if func.start != start || func.size() > LEAF || stack_arity(ix, &func).is_some() {
      return false;
   }
   let steps = func.steps();
   let opens_on_message = matches!(
      steps.first().map(|s| s.op),
      Some(Op::Load { base, size: 8, .. }) if base == message
   );
   opens_on_message
      && steps.iter().any(|s| s.op == Op::Ret)
      && !steps
         .iter()
         .any(|s| matches!(s.op, Op::Call(_) | Op::Jump(_)) && !func_contains(&func, s))
}

/// Whether a jump stays inside `func`, which a branch to a tail call doesn't.
fn func_contains(func: &Func<'_>, step: &crate::index::Step) -> bool {
   match step.op {
      Op::Jump(to) => (func.start..func.end).contains(&to),
      _ => false,
   }
}

/// The marker's naming function and the body's naming call.
///
/// Both load the `message-edited-{}` template. The small loader is the naming
/// function, which then names a second id with a setter as its last call. In
/// the other loader, the body, the first call to that setter after the
/// template is its naming call.
pub fn edited_marker(ix: &Index<'_>) -> Found<EditedMarker> {
   let hit = crate::one("message-edited- literal", &ix.text(MARKER))?;
   let template = hit.saturating_sub(16)..=hit;
   let loaders = ix.literal(MARKER);
   let mut namers = loaders.iter().filter(|f| f.size() <= NAMER).copied();
   let (Some(namer), None) = (namers.next(), namers.next()) else {
      return Err(format!(
         "{} message-edited- loaders, not one naming function",
         loaders.len()
      ));
   };
   if stack_arity(ix, &namer).is_some() {
      return Err(format!(
         "marker naming function {:#x} reads stack arguments",
         namer.start
      ));
   }
   let setter = *namer
      .calls()
      .last()
      .ok_or("marker naming function calls nothing")?;
   let setter_func = ix
      .function(setter)
      .ok_or("marker id setter is not a function")?;
   if stack_arity(ix, &setter_func).is_some() {
      return Err(format!(
         "marker id setter {setter:#x} reads stack arguments"
      ));
   }
   let mut sites = Vec::new();
   for body in loaders.iter().filter(|f| f.start != namer.start) {
      let steps = body.steps();
      let Some(load) = steps
         .iter()
         .position(|s| matches!(s.op, Op::Addr { target, .. } if template.contains(&target)))
      else {
         continue;
      };
      if let Some(call) = steps[load..].iter().find(|s| s.op == Op::Call(setter)) {
         sites.push(call.at);
      }
   }
   let body_site = crate::one("message body marker naming call", &sites)?;
   Ok(EditedMarker {
      name: namer.start,
      body_site,
   })
}
