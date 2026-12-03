//! The message hover bar, where `ui.add-hover-action` buttons go and where
//! `ui.hide-hover-buttons` leaves Discord's own out.
//!
//! The bar's render takes its props, the theme and a flag in registers and
//! returns the bar node. It names a container (`hover-bar`), then threads the
//! bar through one call per part: lists ahead of the buttons (quick
//! reactions), the divider after them, then one call per button, each fed a
//! byte of the props that says whether the button shows.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Native,
      Op,
      Reg,
      Step,
      flow::{
         self,
         Regs,
         Val,
         walk,
      },
   },
   locate::stack_arity,
};

/// A byte of the bar's props and the value that leaves its part out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hide {
   pub offset: usize,
   pub value:  u8,
}

/// Most list calls ahead of the buttons the runtime has detours for.
pub const MAX_LISTS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HoverBar {
   /// `(props, theme, flag) -> bar`, register arguments only.
   pub render:       usize,
   /// The render's call adding Discord's first button (`react`), `(bar, flag,
   /// env) -> bar`, register arguments only. Plugin buttons go in ahead of it.
   pub first_button: usize,
   /// The render's calls adding lists ahead of the buttons, `(bar, &items) ->
   /// bar`, which borrow what they draw, so skipping one leaves nothing
   /// behind.
   pub lists:        Vec<usize>,
   /// The bytes that show each of Discord's buttons and the divider.
   pub hides:        Vec<Hide>,
}

/// Steps after a byte load within which its register reaches a call or test.
const REACH: usize = 16;
/// Steps of a button builder's opening where an `Option<bool>` is tested.
const OPENING: usize = 12;

/// What one byte of the props feeds.
enum Use {
   /// Argument `reg` of the call at step `call`.
   Call { call: usize, reg: Reg },
   /// A `test reg, reg` branch, like the divider's.
   Tested,
}

pub fn hover_bar(ix: &Index<'_>) -> Found<HoverBar> {
   let props = ix.isa.arg(0).ok_or("no first argument register")?;
   let containers = ix
      .literal(b"MESSAGE_UTILITIES_A11Y_LABEL")
      .and(&ix.literal(b"hover-bar"));
   let container = containers.one("hover bar container")?;
   let render = containers.callers().one("hover bar render")?;
   // Build 2383 inlines the render into the message body builder, which takes
   // seven arguments and keeps the props in its own frame, so neither an
   // entry hook nor the props bytes carry over (the accessories hook already
   // owns that entry).
   if let Some(arity) = stack_arity(ix, &render) {
      return Err(format!(
         "hover bar render {:#x} takes {arity} arguments, not the props, theme and flag (inlined)",
         render.start
      ));
   }
   let steps = render.steps();
   let mut regs = Vec::with_capacity(steps.len());
   walk(ix.isa, &steps, |_, _, before| regs.push(*before));
   let mut loads = Vec::new();
   flow::follow(ix.isa, &steps, props, |step, holds| {
      if let Op::Load {
         reg,
         base,
         offset,
         size: 1,
      } = step.op
         && holds(base)
         && let Ok(offset) = usize::try_from(offset)
      {
         loads.push((step.at, reg, offset));
      }
   });
   let index = |at: usize| steps.iter().position(|step| step.at == at);

   let mut hides = Vec::new();
   let mut first_button = None;
   for (at, reg, offset) in loads {
      let Some(at) = index(at) else {
         continue;
      };
      match feeds(ix, &steps[at + 1..steps.len().min(at + 1 + REACH)], reg) {
         Some(Use::Call { call, reg }) => {
            let call = at + 1 + call;
            let Op::Call(callee) = steps[call].op else {
               continue;
            };
            let callee = ix.func(callee)?;
            hides.push(Hide {
               offset,
               value: absent(ix, &callee, reg),
            });
            if first_button.is_none() && builds(ix, &callee, b"react") {
               first_button = Some((call, callee));
            }
         },
         Some(Use::Tested) => hides.push(Hide { offset, value: 0 }),
         None => {},
      }
   }
   let (anchor, button) = first_button.ok_or("no hover bar call adds the react button")?;
   if let Some(arity) = stack_arity(ix, &button) {
      return Err(format!(
         "react button call {:#x} takes {arity} arguments",
         button.start
      ));
   }

   let opened = steps[..anchor]
      .iter()
      .rposition(|step| step.op == Op::Call(container.start))
      .ok_or("no hover bar container ahead of the react button")?;
   let lists = lists(ix, &steps[opened + 1..anchor], &regs[opened + 1..anchor])?;
   hides.sort_unstable_by_key(|hide| hide.offset);
   hides.dedup();
   if hides
      .windows(2)
      .any(|pair| pair[0].offset == pair[1].offset)
   {
      return Err("a hover bar flag is hidden two ways".to_owned());
   }
   Ok(HoverBar {
      render: render.start,
      first_button: steps[anchor].at,
      lists,
      hides,
   })
}

/// The calls in `steps`, between the container and the first button, that
/// take a list on the stack, with the registers before each step.
fn lists(ix: &Index<'_>, steps: &[Step], regs: &[Regs]) -> Found<Vec<usize>> {
   let items = ix.isa.arg(1).ok_or("no second argument register")?;
   let mut lists = Vec::new();
   for (step, before) in steps.iter().zip(regs) {
      let Op::Call(callee) = step.op else {
         continue;
      };
      // The divider's call takes its node, which it then owns.
      if !matches!(before[usize::from(items)], Val::Stack(_)) {
         continue;
      }
      if let Some(arity) = stack_arity(ix, &ix.func(callee)?) {
         return Err(format!(
            "hover bar list {callee:#x} takes {arity} arguments"
         ));
      }
      lists.push(step.at);
   }
   if lists.len() > MAX_LISTS {
      return Err(format!("{} hover bar lists", lists.len()));
   }
   Ok(lists)
}

/// What the byte just loaded into `reg` feeds in `after`, until `reg` is
/// written again.
fn feeds(ix: &Index<'_>, after: &[Step], reg: Reg) -> Option<Use> {
   let args = (1..4).filter_map(|n| ix.isa.arg(n)).collect::<Vec<_>>();
   for (index, step) in after.iter().enumerate() {
      if let Op::Call(_) = step.op {
         return args
            .contains(&reg)
            .then_some(Use::Call { call: index, reg });
      }
      if tests_itself(ix, step, reg) {
         return Some(Use::Tested);
      }
      if step.writes & 1 << reg != 0 {
         return None;
      }
   }
   None
}

/// Whether `step` is `test reg, reg`.
fn tests_itself(ix: &Index<'_>, step: &Step, reg: Reg) -> bool {
   if !matches!(step.native, Native::X86(iced_x86::Mnemonic::Test)) {
      return false;
   }
   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return false;
   };
   let insn = iced_x86::Decoder::new(64, code, iced_x86::DecoderOptions::NONE).decode();
   let number = |register: iced_x86::Register| {
      let full = register.full_register();
      full.is_gpr64().then(|| full.number())
   };
   insn.op0_kind() == iced_x86::OpKind::Register
      && insn.op1_kind() == iced_x86::OpKind::Register
      && number(insn.op0_register()) == Some(usize::from(reg))
      && number(insn.op1_register()) == Some(usize::from(reg))
}

/// The value of the byte argument `reg` that `callee` skips its button on:
/// the `None` it tests for with `cmp reg, value; je` (an `Option<bool>`), else
/// `false`.
fn absent(ix: &Index<'_>, callee: &Func<'_>, reg: Reg) -> u8 {
   let head = callee.head(OPENING);
   let mut found = 0;
   flow::follow(ix.isa, &head, reg, |step, holds| {
      if found != 0 {
         return;
      }
      if let Op::Cmp { reg, value } = step.op
         && holds(reg)
         && let Some(next) = head.iter().find(|next| next.at > step.at)
         && matches!(next.native, Native::X86(iced_x86::Mnemonic::Je))
      {
         found = u8::try_from(value).unwrap_or(0);
      }
   });
   found
}

/// Whether `func`, or a function it calls, loads the button id `id`.
fn builds(ix: &Index<'_>, func: &Func<'_>, id: &[u8]) -> bool {
   let loads = |func: &Func<'_>| {
      func.steps().iter().any(|step| {
         matches!(step.op, Op::Addr { target, .. } if ix.image.read(target, id.len()) == Some(id))
      })
   };
   loads(func)
      || func
         .calls()
         .into_iter()
         .filter_map(|callee| ix.func(callee).ok())
         .any(|callee| loads(&callee))
}
