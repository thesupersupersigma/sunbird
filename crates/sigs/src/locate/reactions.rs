//! The message hover bar's quick reactions, which the `quick-reactions-<n>`
//! tweak raises past Phoenix's three.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
      Step,
      Value,
   },
};

/// How many quick reactions Phoenix ships.
pub const SHIPPED: u8 = 3;
/// The steps the iterator's stores and the collect's call span.
const REACH: usize = 10;

/// The address of the four code bytes that hold the hover bar's quick
/// reaction count, an `imm32` on x86-64 and a `movz` on arm64.
///
/// libdiscord builds the reactions in a function the chat list calls:
/// frecent emojis, backfilled from three defaults when fewer than three are
/// left, then `take(3)` into the list. The take's 3 is written into the
/// iterator's `n` right before the collect, so changing it changes how many
/// emojis the next render keeps. Windows and macOS keep no
/// `composer_shortcodes.rs` location in that function, so it is found among
/// the chat list's callees.
pub fn quick_reaction_take(ix: &Index<'_>) -> Found<usize> {
   let takes = |mut callees: Vec<usize>| {
      callees.sort_unstable();
      callees.dedup();
      callees
         .into_iter()
         .filter_map(|callee| take_site(ix, &ix.func(callee).ok()?))
         .collect::<Vec<_>>()
   };
   let direct = takes(
      ix.source("chat/list.rs")
         .iter()
         .flat_map(Func::calls)
         .collect(),
   );
   if !direct.is_empty() {
      return crate::one("quick reaction take", &direct);
   }
   // Newer builds call the builder two calls down from the chat state.
   let deeper = ix
      .source("chat/state.rs")
      .iter()
      .flat_map(Func::calls)
      .filter_map(|callee| ix.func(callee).ok())
      .flat_map(|func| func.calls())
      .collect();
   crate::one("quick reaction take", &takes(deeper))
}

/// The count the take's code bytes hold.
#[must_use]
pub fn count(isa: Isa, code: [u8; 4]) -> Option<u8> {
   if isa != Isa::Aarch64 {
      return (code[1..] == [0, 0, 0]).then_some(code[0]);
   }
   let word = u32::from_le_bytes(code);
   // `movz` with no shift, either register width.
   if word & 0x7FE0_0000 != 0x5280_0000 {
      return None;
   }
   u8::try_from((word >> 5) & 0xFFFF).ok()
}

/// `code` with its count replaced by `count`.
#[must_use]
pub fn with_count(isa: Isa, code: [u8; 4], count: u8) -> [u8; 4] {
   if isa != Isa::Aarch64 {
      return u32::from(count).to_le_bytes();
   }
   let word = u32::from_le_bytes(code) & !(0xFFFF << 5);
   (word | u32::from(count) << 5).to_le_bytes()
}

/// The count's address in `func`'s only `take(3)`, when it also tests the
/// frecent count against 3 before the backfill.
fn take_site(ix: &Index<'_>, func: &Func<'_>) -> Option<usize> {
   let steps = func.steps();
   let tests = steps
      .windows(2)
      .filter(|pair| {
         matches!(pair[0].op, Op::Cmp { value, .. } if value == u64::from(SHIPPED))
            && matches!(pair[1].op, Op::Branch(_))
      })
      .count();
   if tests != 1 {
      return None;
   }
   let takes = (0..steps.len())
      .filter_map(|at| {
         let near = &steps[at.saturating_sub(REACH)..(at + REACH).min(steps.len())];
         take_store(ix.isa, near, at.min(REACH))
      })
      .collect::<Vec<_>>();
   let [take] = takes[..] else {
      return None;
   };
   let code = ix.image.read(take, 4)?.try_into().ok()?;
   (count(ix.isa, code) == Some(SHIPPED)).then_some(take)
}

/// The count's address when `steps[at]` writes `take(3)`'s `n`: an 8-byte
/// store of 3, directly or through a register, into the iterator the collect
/// right after takes. The stores just before lay the iterator out from its
/// start, with `n` as its last field.
fn take_store(isa: Isa, steps: &[Step], at: usize) -> Option<usize> {
   let three = u64::from(SHIPPED);
   let (store, code) = match steps[at].op {
      Op::Store {
         value: Value::Imm(value),
         ..
      } if value == three => {
         // `REX.W C7 /0 disp8 imm32`, the immediate in the last four bytes.
         (
            at,
            steps[at].at + usize::from(steps[at].len).checked_sub(4)?,
         )
      },
      Op::Imm { reg, value } if value == three => {
         let stored = steps[at + 1..].iter().position(|step| {
            match step.op {
               Op::Store {
                  value: Value::Reg(from),
                  ..
               } => from == reg,
               Op::StorePair { values, .. } => values[1] == reg,
               _ => false,
            }
         })?;
         if steps[at + 1..at + 1 + stored]
            .iter()
            .any(|step| step.writes & (1 << reg) != 0)
         {
            return None;
         }
         (at + 1 + stored, steps[at].at)
      },
      _ => return None,
   };
   // PE arm64 pairs the count with the iterator field before it, `stp x8,
   // x11`.
   let (base, field) = match steps[store].op {
      Op::Store {
         base,
         offset,
         size: 8,
         ..
      } => (base, offset),
      Op::StorePair {
         base,
         offset,
         size: 8,
         ..
      } => (base, offset + 8),
      _ => return None,
   };
   let call = store
      + steps[store..]
         .iter()
         .position(|step| matches!(step.op, Op::Call(_)))?;
   if steps[store + 1..call]
      .iter()
      .any(|step| step.writes & (1 << base) != 0)
   {
      return None;
   }
   // x86-64 stores through the argument register. arm64 points the argument
   // at the iterator, before or after the stores.
   let arg = isa.slot_arg(0)?;
   let start = if base == arg {
      0
   } else {
      let last = steps[..call]
         .iter()
         .rev()
         .find(|step| step.writes & (1 << arg) != 0)?;
      match last.op {
         Op::Offset {
            reg,
            base: from,
            offset,
         } if reg == arg && from == base => offset,
         _ => return None,
      }
   };
   if field <= start {
      return None;
   }
   // PE arm64 lays the iterator out between loading the count and storing
   // it, next to unrelated drop flags.
   let mut laid_out = steps[at..store].iter().any(|step| {
      matches!(step.op, Op::Store { base: to, offset, .. } | Op::StorePair { base: to, offset, .. }
         if to == base && offset == start)
   });
   for step in steps[..at].iter().rev() {
      let offset = match step.op {
         Op::Store {
            base: to, offset, ..
         }
         | Op::StorePair {
            base: to, offset, ..
         } if to == base => offset,
         _ => break,
      };
      if offset < start || offset >= field {
         return None;
      }
      laid_out |= offset == start;
   }
   laid_out.then_some(code)
}
