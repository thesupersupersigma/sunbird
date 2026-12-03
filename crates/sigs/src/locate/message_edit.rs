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
      Op,
   },
   locate::stack_arity,
};

/// The up arrow's pick of the message to edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditLast {
   /// The call in the "last editable message" query, `(message, user) ->
   /// bool`, made on each message newest first until one answers true.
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

/// Source files of the chat's edit actions (`chat::EditLastMessage`).
const EDIT_ACTIONS: &str = "chat/actions/edit.rs";
/// Intermediate functions between an edit action and the query are lock and
/// host thunks of a few dozen bytes.
const THUNK: usize = 0x400;
/// The query is reached through two of them.
const DEPTH: usize = 3;
/// The editable test only reads fields of the message.
const LEAF: usize = 0x100;
/// Steps after the test within which its answer branches back up the loop
/// (two argument moves for the next round, a test and the branch on 2208).
const LOOP_BACK: usize = 6;
/// Steps after the test within which the query reads the id of the message it
/// took.
const REACH: usize = 32;
const MARKER: &[u8] = b"message-edited-";
/// The marker naming function is a couple hundred bytes, the body thousands.
const NAMER: usize = 0x200;

/// The query's call to the editable test, found below the edit actions.
///
/// The query walks a channel's messages newest first, passing `&entry +
/// offset` to a small leaf test in the first argument register, and once one
/// answers true reads the id off the same entry at a larger offset.
pub fn edit_last(ix: &Index<'_>) -> Found<EditLast> {
   let message = ix.isa.arg(0).ok_or("no first argument register")?;
   let mut seen = HashSet::new();
   let mut level = ix.source(EDIT_ACTIONS).iter().copied().collect::<Vec<_>>();
   if level.is_empty() {
      return Err(format!("nothing references {EDIT_ACTIONS}"));
   }
   let mut found = Vec::new();
   for depth in 0..=DEPTH {
      let mut next = Vec::new();
      for func in level {
         if !seen.insert(func.start) {
            continue;
         }
         found.extend(picks_in(ix, func, message));
         if depth < DEPTH {
            next.extend(
               func
                  .calls()
                  .into_iter()
                  .filter_map(|callee| ix.function(callee))
                  .filter(|callee| callee.start != func.start)
                  .filter(|callee| depth + 1 == DEPTH || callee.size() <= THUNK),
            );
         }
      }
      level = next;
   }
   found.sort_unstable_by_key(|pick| pick.site);
   found.dedup();
   match found[..] {
      [pick] => Ok(pick),
      _ => Err(format!("edit last message test matched {found:x?}")),
   }
}

/// Each call in `func` to a leaf test of `&base[k]` whose false answer
/// branches back up a loop, followed by a load of `base[x]`, `x > k`.
fn picks_in(ix: &Index<'_>, func: Func<'_>, message: crate::index::Reg) -> Vec<EditLast> {
   let steps = func.steps();
   let mut picks = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Call(test) = step.op else {
         continue;
      };
      let Some((base, entry)) = steps[..at].iter().rev().take(4).find_map(|s| {
         match s.op {
            Op::Offset { reg, base, offset } if reg == message && offset >= 0 => {
               Some((base, offset))
            },
            _ => None,
         }
      }) else {
         continue;
      };
      // A false answer moves on to the next message, back up the loop.
      let loops = steps[at + 1..]
         .iter()
         .take(LOOP_BACK)
         .any(|s| matches!(s.op, Op::Branch(to) if to < step.at && to >= func.start));
      if !loops || !is_leaf_test(ix, test, message) {
         continue;
      }
      let id = steps[at + 1..].iter().take(REACH).find_map(|s| {
         match s.op {
            Op::Load {
               base: from,
               offset,
               size: 8,
               ..
            } if from == base && offset > entry => Some(offset - entry),
            _ => None,
         }
      });
      if let Some(id) = id {
         picks.push(EditLast {
            site:    step.at,
            message: id.unsigned_abs(),
         });
      }
   }
   picks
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
