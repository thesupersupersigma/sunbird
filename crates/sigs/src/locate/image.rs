//! GPUI's `Img` builders, which draw a raster image from a URL or from an
//! asset path.
//!
//! `img(&str)` turns a string that parses as a URL into `Resource::Uri`,
//! fetched through GPUI's HTTP client, and anything else into
//! `Resource::Embedded`, read through the asset source. Discord calls it with
//! bundled `.svg` and `.png` paths as `(out, ptr, len)`, so it is the callee
//! most of those calls share among functions that also copy an
//! `Interactivity`. Its callers move the `Img` through style setters into
//! `Img::into_any_element`, the call whose result leaves the frame.

use std::collections::HashMap;

use crate::{
   Found,
   index::{
      Index,
      Op,
      Reg,
      flow::{
         self,
         Val,
      },
   },
};

/// Callers passing `img(&str)` an asset path, 26 to 30 on Windows, Linux and
/// macOS builds so far.
const MIN_PATH_SITES: usize = 8;

/// Callers of `img(&str)` that move the `Img` into `into_any_element`: 3 on
/// Windows and Linux x86-64, 2 on macOS and 1 on Linux arm64, where the rest
/// return the `Img` itself. `copies_element` checks the size on top.
const MIN_ANY_SITES: usize = 1;

/// The longest asset path Discord passes.
const MAX_PATH: usize = 200;

/// GPUI's `Img` element builders.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ImgBuilders {
   /// `img(&str)`: `(out, ptr, len) -> Img`.
   pub new:       usize,
   /// `Img::into_any_element`: `(out, &Img) -> AnyElement`.
   pub into_any:  usize,
   /// `Img`'s size, which `into_any` copies.
   pub size:      usize,
   /// Where `Img` keeps its boxed `StyleRefinement`.
   pub style_box: usize,
}

/// Finds `img(&str)` and `Img::into_any_element`. `interactivity` is the size
/// of `gpui::Interactivity`, which every element builder copies in.
pub fn img_builders(ix: &Index<'_>, interactivity: usize) -> Found<ImgBuilders> {
   let isa = ix.isa;
   let out = isa.slot().ok_or("no return slot register")?;
   let ptr = isa.slot_arg(0).ok_or("no first argument register")?;
   let (new, callers) = img_new(ix, interactivity)?;

   // `into_any_element` copies the element into its frame and hands the copy
   // on, where a style setter copies it straight into its result.
   let copies_element = |callee: usize| {
      let head = ix.func(callee).ok()?.head(16);
      let mut size = None;
      let mut handed_on = false;
      flow::walk(isa, &head, |_, step, regs| {
         match step.op {
            Op::Imm { reg, value } if Some(reg) == isa.arg(2) && size.is_none() => {
               size = usize::try_from(value).ok();
            },
            Op::Call(_) if size.is_some() => {
               handed_on |= matches!(regs[usize::from(ptr)], Val::Stack(_));
            },
            _ => {},
         }
      });
      size.filter(|size| handed_on && (interactivity..interactivity + 0x400).contains(size))
   };

   let mut votes = HashMap::<usize, usize>::new();
   let mut boxes = HashMap::<usize, usize>::new();
   for caller in callers {
      let steps = ix.func(caller)?.flat_steps();
      let mut held = Vec::<isize>::new();
      let mut ended = Vec::new();
      let mut loaded = Vec::<(Reg, usize)>::new();
      flow::walk(isa, &steps, |_, step, regs| {
         // An inlined style setter loads the style box from the held `Img`
         // and writes the style through it, where a copy stores to the stack.
         if let Op::Store { base, .. } | Op::StorePair { base, .. } = step.op
            && let Some(at) = loaded.iter().position(|&(reg, _)| reg == base)
         {
            *boxes.entry(loaded.swap_remove(at).1).or_default() += 1;
         }
         if matches!(step.op, Op::Call(_)) {
            loaded.clear();
         }
         loaded.retain(|&(reg, _)| step.writes & 1 << reg == 0);
         if let Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } = step.op
            && let Val::Stack(at) = regs[usize::from(base)]
         {
            loaded.extend(held.iter().find_map(|&slot| {
               let field = usize::try_from(at + offset - slot).ok()?;
               (0x100..0x800).contains(&field).then_some((reg, field))
            }));
         }
         if let Op::Store { base, offset, .. } | Op::StorePair { base, offset, .. } = step.op
            && let Val::Stack(at) = regs[usize::from(base)]
         {
            held.retain(|&slot| slot != at + offset);
         }
         let Op::Call(callee) = step.op else {
            return;
         };
         match (regs[usize::from(out)], regs[usize::from(ptr)]) {
            (Val::Stack(slot), _) if callee == new => held.push(slot),
            (Val::Stack(slot), Val::Stack(from)) if held.contains(&from) => held.push(slot),
            // On x86 the return slot is also `self`, so only arm64's `x8`
            // tells a new object built into a held slot from a method on it.
            (Val::Stack(slot), _) if isa.arg(0) != Some(out) => held.retain(|&at| at != slot),
            (Val::Stack(_), _) => {},
            (_, Val::Stack(from)) if held.contains(&from) => ended.push(callee),
            _ => {},
         }
      });
      ended.sort_unstable();
      ended.dedup();
      for callee in ended {
         if copies_element(callee).is_some() {
            *votes.entry(callee).or_default() += 1;
         }
      }
   }
   let mut ranked = votes.into_iter().collect::<Vec<_>>();
   ranked.sort_unstable_by_key(|&(_, count)| std::cmp::Reverse(count));
   let (into_any, count) = *ranked.first().ok_or("no caller moves the Img out")?;
   if count < MIN_ANY_SITES || ranked.get(1).is_some_and(|&(_, next)| next == count) {
      return Err(format!("Img::into_any_element votes: {ranked:x?}"));
   }
   let size = copies_element(into_any).ok_or("Img size not found")?;
   let mut box_votes = boxes
      .into_iter()
      .filter(|&(offset, _)| offset + 8 <= size)
      .collect::<Vec<_>>();
   box_votes.sort_unstable_by_key(|&(_, count)| std::cmp::Reverse(count));
   // The style box led 10 to 3 on Linux x86-64 and 11 to 2 on Windows.
   let style_box = match box_votes[..] {
      [(offset, _)] => offset,
      [(offset, count), (_, next), ..] if count > 2 * next => offset,
      _ => return Err(format!("Img style box votes: {box_votes:x?}")),
   };
   Ok(ImgBuilders {
      new,
      into_any,
      size,
      style_box,
   })
}

/// `img(&str)` and the functions passing it an asset path.
fn img_new(ix: &Index<'_>, interactivity: usize) -> Found<(usize, Vec<usize>)> {
   let isa = ix.isa;
   let ptr = isa.slot_arg(0).ok_or("no first argument register")?;
   let len = isa.slot_arg(1).ok_or("no second argument register")?;
   let asset_path = |target: usize, size: u64| {
      let Ok(size) = usize::try_from(size) else {
         return false;
      };
      (5..=MAX_PATH).contains(&size)
         && ix.image.read(target, size).is_some_and(|path| {
            (path.ends_with(b".svg") || path.ends_with(b".png"))
               && path
                  .iter()
                  .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(byte))
         })
   };
   let mut path_sites = HashMap::<usize, Vec<usize>>::new();
   for needle in [&b".svg"[..], b".png"] {
      for func in ix.literal(needle).iter() {
         let steps = func.flat_steps();
         flow::walk(isa, &steps, |_, step, regs| {
            if let Op::Call(callee) = step.op
               && let (Val::Addr(target), Val::Imm(size)) =
                  (regs[usize::from(ptr)], regs[usize::from(len)])
               && asset_path(target, size)
            {
               path_sites.entry(callee).or_default().push(func.start);
            }
         });
      }
   }
   let copies_interactivity = |callee: usize| {
      ix.func(callee).is_ok_and(|func| {
         func.steps().iter().any(|step| {
            matches!(step.op, Op::Imm { reg, value }
               if Some(reg) == isa.arg(2) && value == interactivity as u64)
         })
      })
   };
   path_sites
      .into_iter()
      .map(|(callee, mut callers)| {
         callers.sort_unstable();
         callers.dedup();
         (callee, callers)
      })
      .filter(|(callee, callers)| callers.len() >= MIN_PATH_SITES && copies_interactivity(*callee))
      .max_by_key(|(_, callers)| callers.len())
      .ok_or_else(|| "no element builder takes asset paths".to_owned())
}
