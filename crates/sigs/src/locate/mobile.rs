//! Locators for the Android and iOS hosts, one Rust tree.

use phoenix_hook::arm64::Insn;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
      flow,
   },
   locate::CodePatch,
   one,
};

/// The access gate's two evaluators, which open it when both return
/// `Some(true)`. They share a body: compare the gate state with 2, read a
/// flag byte off the first argument, and return 2 (`None`) early.
pub fn access_gate(ix: &Index<'_>) -> Found<[usize; 2]> {
   const HEAD: usize = 14;
   let this = ix.isa.arg(0).ok_or("no first argument register")?;
   let ret = ix.isa.ret();
   let shaped = |head: &[Step]| {
      if !head.iter().any(|step| matches!(step.op, Op::Cmp { value: 2, .. })) {
         return false;
      }
      let mut flags = vec![false; head.len()];
      flow::walk(ix.isa, head, |at, step, regs| {
         flags[at] = match step.op {
            Op::Load { base, size: 1, .. } => base == this,
            // Past 4095 the flag's offset goes in a register.
            Op::LoadIndexed {
               base,
               index,
               size: 1,
               ..
            } => base == this && matches!(regs[usize::from(index)], flow::Val::Imm(_)),
            _ => false,
         };
      });
      let mut steps = head.iter().zip(flags);
      steps.any(|(step, _)| matches!(step.op, Op::Cmp { value: 2, .. }))
         && steps.any(|(_, flag)| flag)
         && steps.any(|(step, _)| matches!(step.op, Op::Imm { reg, value: 2 } if reg == ret))
         && steps.next().map(|(step, _)| step.op) == Some(Op::Ret)
   };
   let mut evaluators = ix
      .heads(HEAD, shaped)
      .into_iter()
      .map(|func| func.start)
      .collect::<Vec<usize>>();
   evaluators.sort_unstable();
   match evaluators[..] {
      [first, second] => Ok([first, second]),
      _ => {
         Err(format!(
            "access gate matched {} evaluators",
            evaluators.len()
         ))
      },
   }
}

/// The iOS build expiry check, which writes `Valid` (0), `ExpiringSoon` (1)
/// or `Expired` (2) to its `sret` return slot.
///
/// Anchored from the disconnect helper that logs `"build expired:
/// disconnecting"`: its first call is the expiry coordinator, which evaluates
/// the current status into its own `sret` slot by calling this leaf evaluator.
pub fn build_expiry(ix: &Index<'_>) -> Found<usize> {
   let disconnect = ix
      .literal(b"build expired: disconnecting")
      .one("build expiry disconnect")?;
   let check = disconnect.call(0)?;
   let sret = ix.isa.sret();
   let mut forwarded = Vec::new();
   flow::follow(ix.isa, &check.flat_steps(), sret, |step, holds| {
      if let Op::Call(target) = step.op
         && holds(sret)
      {
         forwarded.push(target);
      }
   });
   forwarded.sort_unstable();
   forwarded.dedup();
   let evaluator = if forwarded.is_empty() {
      // If the coordinator stops forwarding its own `sret` directly (for
      // example by evaluating into a stack temp), pick the unique leaf callee
      // that writes a discriminant to `[sret]`.
      let mut leaves = check.calls();
      leaves.sort_unstable();
      leaves.dedup();
      leaves.retain(|&target| {
         ix.func(target)
            .is_ok_and(|func| is_leaf(&func) && writes_discriminant(ix, &func))
      });
      one("build expiry check", &leaves)?
   } else {
      one("build expiry check", &forwarded)?
   };
   let func = ix.func(evaluator)?;
   if !writes_discriminant(ix, &func) {
      return Err(format!(
         "build expiry check at {evaluator:#x} does not write its return slot"
      ));
   }
   Ok(evaluator)
}

fn is_leaf(func: &Func<'_>) -> bool {
   func.calls().is_empty() && !func.steps().iter().any(flow::calls)
}

/// Whether `func` stores a 1- or 4-byte discriminant at offset 0 of its `sret`
/// slot (matching the `str wzr, [x8]; ret` patch).
fn writes_discriminant(ix: &Index<'_>, func: &Func<'_>) -> bool {
   let sret = ix.isa.sret();
   let mut writes = false;
   flow::follow(ix.isa, &func.flat_steps(), sret, |step, holds| {
      match step.op {
         Op::Store {
            base,
            offset: 0,
            size: 1 | 4,
            ..
         }
         | Op::StorePair {
            base,
            offset: 0,
            size: 4,
            ..
         } if holds(base) => writes = true,
         _ => {},
      }
   });
   writes
}

const NOP: u32 = 0xD503_201F;

/// The media viewer's gate on its favorite star.
///
/// The gate skips still images (kind 0, not animated) and plain videos
/// (kind 1) and flags GIF videos (kind 2). Patching both skips to `nop` and
/// the flag to `kind >= 1` gives them the star, plain videos saved as videos.
pub fn viewer_star(ix: &Index<'_>) -> Found<[CodePatch; 4]> {
   if ix.isa != Isa::Aarch64 {
      return Err("the viewer star patches are arm64 code".to_owned());
   }
   let word = |at: usize| {
      ix.image
         .read_u32(at)
         .ok_or_else(|| format!("{at:#x} is unmapped"))
   };
   let viewer = ix.literal(b"viewer-favorite").one("media viewer star")?;
   let steps = viewer.steps();
   let star = steps
      .iter()
      .find_map(|s| {
         match s.op {
            Op::Addr { target, .. } if ix.image.read(target, 15) == Some(b"viewer-favorite") => {
               Some(s.at)
            },
            _ => None,
         }
      })
      .ok_or("media viewer star is not an address load")?;
   let (kind, merge, video, still) = star_gate(&steps, ix.isa.sp(), star)?;
   let (cmp, cset) = video_flag(ix, &steps[merge..], kind)?;
   let video = match video {
      VideoSkip::Taken(at) => CodePatch::at(ix, at, &NOP.to_le_bytes())?,
      // `b.ne merge` with its condition set to `al` always takes it.
      VideoSkip::Around(at) => CodePatch::at(ix, at, &((word(at)? & !0xF) | 0xE).to_le_bytes())?,
   };
   // `subs wzr, wK, #imm`: imm12 sits at bits 10..22.
   let cmp_one = (word(cmp)? & !(0xFFF << 10)) | (1 << 10);
   // `cset wV, eq` is `csinc wV, wzr, wzr, ne`; `hs` inverts to `lo` (3).
   let cset_hs = (word(cset)? & !(0xF << 12)) | (3 << 12);
   // The flag first, so a video never reaches the star before it is one.
   Ok([
      CodePatch::at(ix, cmp, &cmp_one.to_le_bytes())?,
      CodePatch::at(ix, cset, &cset_hs.to_le_bytes())?,
      video,
      CodePatch::at(ix, still, &NOP.to_le_bytes())?,
   ])
}

/// How the video arm of [`viewer_star`]'s gate skips plain videos.
#[derive(Clone, Copy)]
enum VideoSkip {
   /// `b.eq none; b merge`
   Taken(usize),
   /// `b.ne merge; b none`
   Around(usize),
}

/// The kind test of [`viewer_star`]'s gate before the star load at `star`, as
/// `(kind register, merge's index in steps, video skip, still skip)`.
fn star_gate(steps: &[Step], sp: Reg, star: usize) -> Found<(Reg, usize, VideoSkip, usize)> {
   let index_of = |at: usize| steps.iter().position(|s| s.at == at);
   let gates = steps.windows(2).enumerate().filter_map(|(at, pair)| {
      let Op::Load {
         reg: kind,
         base,
         offset,
         size: 1,
      } = pair[0].op
      else {
         return None;
      };
      let Native::Arm64(Insn::Cbz {
         rt,
         nonzero: false,
         target: image,
      }) = pair[1].native
      else {
         return None;
      };
      if base != sp || rt != kind {
         return None;
      }
      // The video arm: `cmp wK, #1; b.eq none; b star`.
      let rest = steps.get(at + 2..at + 8)?;
      let cmp = rest
         .iter()
         .position(|s| matches!(s.op, Op::Cmp { reg, value: 1 } if reg == kind))?;
      let branch = rest[cmp + 1..]
         .iter()
         .position(|s| !matches!(s.op, Op::Load { .. } | Op::LoadPair { .. }))?
         + cmp
         + 1;
      let (video, Op::Jump(jump)) = (rest.get(branch)?, rest.get(branch + 1)?.op) else {
         return None;
      };
      let (none, merge, skip) = match video.native {
         Native::Arm64(Insn::BCond { cond: 0, target }) => {
            (target, jump, VideoSkip::Taken(video.at))
         },
         Native::Arm64(Insn::BCond { cond: 1, target }) => {
            (jump, target, VideoSkip::Around(video.at))
         },
         _ => return None,
      };
      // The image arm tests the animated byte just below the kind.
      let image = index_of(image)?;
      let (animated, base, below) = steps[image..].iter().take(2).find_map(|s| {
         match s.op {
            Op::Load {
               reg,
               base,
               offset,
               size: 1,
            } => Some((reg, base, offset)),
            _ => None,
         }
      })?;
      let still = steps[image..].iter().take(10).find(|s| {
         match s.native {
            Native::Arm64(Insn::BCond { cond: 1, target }) => target == none,
            Native::Arm64(Insn::Cbz {
               rt,
               nonzero: false,
               target,
            }) => rt == animated && target == none,
            _ => false,
         }
      })?;
      let tests = matches!(still.native, Native::Arm64(Insn::Cbz { .. }))
         || steps[image..index_of(still.at)?]
            .iter()
            .any(|s| matches!(s.op, Op::Cmp { reg, value: 1 } if reg == animated));
      let merged = index_of(merge)?;
      (base == sp
         && (below + 8..=below + 9).contains(&offset)
         && tests
         && merged == index_of(still.at)? + 1
         && merge < star)
         .then_some((kind, merged, skip, still.at))
   });
   one("media viewer star gate", &gates.collect::<Vec<_>>())
}

/// `cmp wK, #2; ...; cset wV, eq` with no other flag reader before the next
/// call, as `(cmp, cset)`.
fn video_flag(ix: &Index<'_>, steps: &[Step], kind: u8) -> Found<(usize, usize)> {
   let cset_eq = |s: &Step| {
      ix.image
         .read_u32(s.at)
         .is_some_and(|w| w & !0x1F == 0x1A9F_17E0)
   };
   let found = steps.iter().enumerate().filter_map(|(at, s)| {
      if !matches!(s.op, Op::Cmp { reg, value: 2 } if reg == kind) {
         return None;
      }
      let cset = steps.get(at + 1..at + 4)?.iter().position(cset_eq)? + at + 1;
      let call = steps[cset..]
         .iter()
         .position(|s| matches!(s.op, Op::Call(_)))?
         + cset;
      let reads_flags = steps[at + 1..call]
         .iter()
         .any(|s| matches!(s.op, Op::Branch(_)) || (s.at != steps[cset].at && cset_eq(s)));
      (!reads_flags).then_some((s.at, steps[cset].at))
   });
   one("media viewer video flag", &found.collect::<Vec<_>>())
}
