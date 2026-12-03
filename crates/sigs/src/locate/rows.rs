//! The member and DM list rows, where `phoenix.ui.addMemberDecoration` draws.
//!
//! x86 hooks the `Div::child` calls adding the name through islands, arm64
//! the name closure and the DM row at their entries.

use iced_x86::{
   Decoder,
   DecoderOptions,
   Instruction,
   Mnemonic,
   OpKind,
   Register,
};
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
      Value,
      flow::{
         self,
         Regs,
         Val,
      },
   },
   locate::{
      Frame,
      regs_of,
   },
};

const MEMBER_ID: &[u8] = b"member-{}-{}";
const DM_NAME_BOX: &[u8] = b"dm-name-bounds";
const DM_STATUS: &[u8] = b"dm-status";
/// How many steps before a call its arguments are set.
const NEAR: usize = 12;
const CALL_REACH: usize = 40;
const CHILD_REACH: usize = 400;
const ENV_REACH: isize = 0x80;
/// The callee-saved registers a System V closure keeps its environment in.
const SAVED: [(Reg, Register); 5] = [
   (3, Register::RBX),
   (12, Register::R12),
   (13, Register::R13),
   (14, Register::R14),
   (15, Register::R15),
];

/// The member list's row renderer, the function formatting `member-{}-{}`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MemberRow {
   pub func: usize,
   /// `[env+env]` of the name closure points at the member's user id.
   pub env:  usize,
   pub name: MemberName,
}

/// Where the member's name joins its row.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum MemberName {
   /// The name closure's `Div::child(sret, div, &name)` calls, one per branch.
   /// `[frame+closure_slot]` holds the environment, or `frame` is it.
   Calls {
      sites:        Vec<usize>,
      frame:        Frame,
      closure_slot: Option<usize>,
   },
   /// The name closure, `(sret: x8, row: x0, env: x1) -> Div`.
   Closure(usize),
}

/// The DM list's row renderer and its call adding the name box. The
/// recipient is an `Option<UserId>`, `[some]` its tag and `[user]` its id.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct DmRow {
   pub func:      usize,
   pub site:      usize,
   pub some:      usize,
   pub user:      usize,
   pub recipient: Recipient,
}

/// What [`DmRow`]'s `some` and `user` are offsets into.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum Recipient {
   /// The frame the island at the call hands the detour.
   Frame(Frame),
   /// The row's props, its second argument. `child` is
   /// `Div::child::<AnyElement>`, matched by its return to the call.
   Props { child: usize },
}

/// A function's steps with the registers before each.
struct Code {
   steps: Vec<Step>,
   regs:  Vec<Regs>,
}

impl Code {
   fn new(ix: &Index<'_>, steps: Vec<Step>) -> Self {
      let regs = regs_of(ix, &steps);
      Self { steps, regs }
   }

   /// Where `[base+offset]` is at `steps[at]`, from the stack pointer at entry.
   fn stack(&self, at: usize, base: Reg, offset: isize) -> Option<isize> {
      match self.regs[at][usize::from(base)] {
         Val::Stack(addr) => Some(addr + offset),
         _ => None,
      }
   }
}

/// Locates [`MemberRow`]: the row stores the address of the id slot it
/// formats `member-{}-{}` from in the environment of the closure adding the
/// name.
pub fn member_row(ix: &Index<'_>) -> Found<MemberRow> {
   let isa = ix.isa;
   let (Some(env_arg), Some(id_arg)) = (isa.slot_arg(1), isa.slot_arg(2)) else {
      return Err("no argument registers".to_owned());
   };
   let anchors = ix.text(MEMBER_ID);
   // Other views format the same id, but only the list's row hands it to the
   // closure adding the name.
   crate::locate::one_decoded("member row", loaders(ix, &anchors), |func| {
      member_row_in(ix, func, &anchors, env_arg, id_arg)
   })
}

/// [`member_row`] in one function loading the id template.
fn member_row_in(
   ix: &Index<'_>,
   func: Func<'_>,
   anchors: &[usize],
   env_arg: Reg,
   id_arg: Reg,
) -> Found<MemberRow> {
   let isa = ix.isa;
   let code = Code::new(ix, func.flat_steps());
   let template = code
      .steps
      .iter()
      .position(|step| loaded(step).is_some_and(|target| anchors.contains(&target)))
      .ok_or("member row template load not found")?;
   let id = (template.saturating_sub(NEAR)..template)
      .rev()
      .find(|&at| code.steps[at].writes & 1 << id_arg != 0)
      .and_then(|at| {
         let (reg, base, offset) = load(&code.steps[at])?;
         code.stack(at, base, offset).filter(|_| reg == id_arg)
      })
      .ok_or("member row id slot not found")?;
   let mut found = Vec::new();
   for (at, step) in code.steps.iter().enumerate() {
      let Some((value, base, offset)) = store(step) else {
         continue;
      };
      let Some(field) = code.stack(at, base, offset) else {
         continue;
      };
      if code.regs[at][usize::from(value)] != Val::Stack(id) {
         continue;
      }
      found.extend(
         (at + 1..code.steps.len().min(at + CALL_REACH)).find_map(|call| {
            let closure = callee(&code.steps[call])?;
            let env = field - code.stack(call, env_arg, 0)?;
            (1..=ENV_REACH)
               .contains(&env)
               .then_some((closure, env.cast_unsigned()))
         }),
      );
   }
   found.sort_unstable();
   found.dedup();
   let mut rows = found
      .into_iter()
      .filter_map(|(closure, env)| {
         let name = match isa {
            Isa::X86_64 { win64 } => name_calls(ix, closure, win64).ok()?,
            _ => reads_user(ix, closure, env).then_some(MemberName::Closure(closure))?,
         };
         Some(MemberRow {
            func: func.start,
            env,
            name,
         })
      })
      .collect::<Vec<_>>();
   match rows.len() {
      1 => Ok(rows.remove(0)),
      count => Err(format!("member name closure matched {count} times")),
   }
}

/// The closure's `Div::child` calls adding the element its name row was
/// returned into, in every branch. Styled names first wrap the name from the
/// environment with the same `Div::child`, which those calls skip.
fn name_calls(ix: &Index<'_>, closure: usize, win64: bool) -> Found<MemberName> {
   let isa = ix.isa;
   let env_arg = isa.slot_arg(1).ok_or("no argument registers")?;
   let (frame_reg, frame) = x86_frame(win64);
   let code = Code::new(ix, ix.func(closure)?.steps());
   let (saved, held, frame, closure_slot) = code
      .steps
      .iter()
      .enumerate()
      .take(NEAR + 4)
      .find_map(|(at, step)| {
         if let Op::Move { dst, src } = step.op
            && src == env_arg
         {
            let &(_, register) = SAVED.iter().find(|&&(reg, _)| reg == dst)?;
            return Some((at, Some(dst), Frame::Reg(register), None));
         }
         let (value, base, offset) = store(step)?;
         let slot = usize::try_from(offset).ok()?;
         (value == env_arg && base == frame_reg).then_some((at, None, frame, Some(slot)))
      })
      .ok_or("member name closure keeps no environment")?;
   let calls = (0..code.steps.len())
      .filter_map(|at| Some((at, callee(&code.steps[at])?, code.stack(at, env_arg, 0)?)))
      .filter(|&(at, _, slot)| {
         // macOS copies each half as two 8-byte stores.
         let copied = |half: isize| {
            (at.saturating_sub(NEAR)..at).any(|copy| {
               let stored = match (vector(ix, &code.steps[copy]), store(&code.steps[copy])) {
                  (Some((false, _, base, offset)), _) | (_, Some((_, base, offset))) => {
                     code.stack(copy, base, offset)
                  },
                  _ => None,
               };
               stored == Some(slot + half)
            })
         };
         copied(0) && copied(16)
      })
      .collect::<Vec<_>>();
   let &(_, child, _) = calls.first().ok_or("member name adds no element")?;
   let sites = calls
      .iter()
      .filter(|&&(at, target, slot)| {
         (target == child || same_code(ix, target, child))
            && hookable(ix, &code.steps[at])
            && returned_into(ix, &code, 0, at, slot, false).is_some()
      })
      .map(|&(at, ..)| at)
      .collect::<Vec<_>>();
   let &last = sites.last().ok_or("member name calls not found")?;
   if let Some(reg) = held {
      let between = code
         .steps
         .get(saved + 1..last)
         .ok_or("member name calls precede the environment save")?;
      if between.iter().any(|step| step.writes & 1 << reg != 0) {
         return Err("member name closure overwrites its environment".to_owned());
      }
   }
   Ok(MemberName::Calls {
      sites: sites.into_iter().map(|at| code.steps[at].at).collect(),
      frame,
      closure_slot,
   })
}

/// Whether `closure`, of 100 instructions or more, reads the user id behind
/// `[x1+env]`.
fn reads_user(ix: &Index<'_>, closure: usize, env: usize) -> bool {
   let Ok(func) = ix.func(closure) else {
      return false;
   };
   let steps = func.flat_steps();
   let mut reads = false;
   let mut index = 0;
   flow::follow(ix.isa, &steps, 1, |step, holds| {
      index += 1;
      let Some((ptr, base, offset)) = load(step) else {
         return;
      };
      if !holds(base) || offset.cast_unsigned() != env {
         return;
      }
      for next in steps[index..].iter().take(4) {
         if matches!(load(next), Some((_, base, 0)) if base == ptr) {
            reads = true;
         }
         if next.writes & 1 << ptr != 0 || flow::calls(next) {
            break;
         }
      }
   });
   func.size() / 4 >= 100 && reads
}

/// Locates [`DmRow`]: the call adding the box built around the recipient's
/// name to the row, which loads `dm-status` for the presence dot. ELF builds
/// inline the box into the row.
pub fn dm_row(ix: &Index<'_>) -> Found<DmRow> {
   let isa = ix.isa;
   let element = isa.slot_arg(1).ok_or("no argument registers")?;
   let boxes = ix.text(DM_NAME_BOX);
   let name_box = one_loader(ix, &boxes, "DM name box")?;
   let status = ix
      .text(DM_STATUS)
      .into_iter()
      .flat_map(|anchor| ix.loads_of(anchor..anchor + 1))
      .map(|(site, _)| site)
      .collect::<Vec<_>>();
   let loads_status = |func: &Func<'_>| {
      status
         .iter()
         .any(|site| (func.start..func.end).contains(site))
   };
   let inlined = loads_status(&name_box);
   let row = if inlined {
      name_box
   } else {
      name_box.flat_callers().one("DM row")?
   };
   if !loads_status(&row) {
      return Err("DM row does not load dm-status".to_owned());
   }
   let code = Code::new(ix, row.flat_steps());
   let box_steps = name_box.flat_steps();
   let anchor = code
      .steps
      .iter()
      .position(|step| {
         if inlined {
            loaded(step).is_some_and(|target| boxes.contains(&target))
         } else {
            callee(step) == Some(name_box.start)
         }
      })
      .ok_or("DM name box not found in its row")?;
   let (call, child) = (anchor + 1..code.steps.len().min(anchor + 1 + CHILD_REACH))
      .find_map(|at| {
         let target = callee(&code.steps[at])?;
         returned_into(ix, &code, anchor, at, code.stack(at, element, 0)?, false)?;
         let inner = if inlined {
            &code.steps[anchor..at]
         } else {
            &box_steps[..]
         };
         let in_box = inner
            .iter()
            .filter_map(callee)
            .any(|other| other == target || same_code(ix, other, target));
         (in_box && is_child(ix, target)).then_some((at, target))
      })
      .ok_or("DM name child call not found")?;
   let in_row = |step: &&Step| (row.start..row.end).contains(&step.at);
   let site = match Some(&code.steps[call]).filter(in_row) {
      Some(step) => step.at,
      None => {
         code.steps[..call]
            .iter()
            .rfind(in_row)
            .ok_or("DM name child call is outlined")?
            .at
            + 4
      },
   };
   let (some, user, recipient) = if let Isa::X86_64 { win64 } = isa {
      if !hookable(ix, &code.steps[call]) {
         return Err("DM name child call cannot be hooked".to_owned());
      }
      let (base, frame) = x86_frame(win64);
      let at = code.steps.iter().position(|step| status.contains(&step.at));
      let (some, user) = at
         .and_then(|at| option_user(&code.steps, at, base))
         .ok_or_else(|| format!("DM recipient slots not decoded in {:#x}", row.start))?;
      (some, user, Recipient::Frame(frame))
   } else {
      let (some, user) = dm_props(isa, &code.steps).ok_or("DM recipient props not decoded")?;
      (some, user, Recipient::Props { child })
   };
   Ok(DmRow {
      func: row.start,
      site,
      some,
      user,
      recipient,
   })
}

/// Whether `target` can be `Div::child::<AnyElement>`, which on arm64 keeps
/// `x0` and `x8` and converts the child. Windows spills `x0` to the frame.
fn is_child(ix: &Index<'_>, target: usize) -> bool {
   ix.isa != Isa::Aarch64
      || ix.func(target).is_ok_and(|child| {
         let head = child.head(10);
         let keeps = |reg| {
            head.iter().any(|step| {
               match step.op {
                  Op::Move { src, .. } => src == reg,
                  Op::Store {
                     value: Value::Reg(value),
                     base: 29,
                     size: 8,
                     ..
                  } => value == reg,
                  _ => false,
               }
            })
         };
         child.size() / 4 <= 64 && keeps(0) && keeps(8)
      })
}

/// The frame slots after the `dm-status` load at `anchor`: the row copies the
/// option from its props, `mov rax, [r]; mov [frame+some], rax; mov rax,
/// [r+8]; mov [frame+user], rax`, and tests `cmp qword ptr [frame+some], 0`.
fn option_user(steps: &[Step], anchor: usize, base: Reg) -> Option<(usize, usize)> {
   // `(register, frame offset)`. The copies go through `rax` up to build 2383,
   // which uses `rcx`.
   let frame_slot = |found: Option<(Reg, Reg, isize)>| {
      match found? {
         (reg, from, offset) if from == base => Some((reg, offset)),
         _ => None,
      }
   };
   let (_, user) = steps
      .get(anchor..)?
      .iter()
      .take(8)
      .find_map(|step| frame_slot(load(step)))?;
   let at = steps
      .iter()
      .position(|step| frame_slot(store(step)).is_some_and(|(_, at)| at == user))?;
   let (user_reg, _) = frame_slot(store(&steps[at]))?;
   let [load_some, store_some, load_user] = steps.get(at.checked_sub(3)?..at)? else {
      return None;
   };
   let (some_reg, some) = frame_slot(store(store_some))?;
   let (Some((tag, props, 0)), Some((id, from, 8))) = (load(load_some), load(load_user)) else {
      return None;
   };
   if tag != some_reg || id != user_reg {
      return None;
   }
   let tested = steps.iter().any(|step| {
      step.op
         == Op::CmpMem {
            base,
            offset: some,
            size: 8,
            value: 0,
         }
   });
   (props == from && tested).then_some((usize::try_from(some).ok()?, usize::try_from(user).ok()?))
}

/// The recipient's `Option<UserId>` in the props the row takes in `x1`: the
/// first pair loaded from them whose first word is tested as the tag.
fn dm_props(isa: Isa, steps: &[Step]) -> Option<(usize, usize)> {
   let mut found = None;
   let mut index = 0;
   flow::follow(isa, steps, 1, |step, holds| {
      index += 1;
      let Op::LoadPair {
         regs: [some, _],
         base,
         offset,
         size: 8,
      } = step.op
      else {
         return;
      };
      if found.is_some() || !holds(base) {
         return;
      }
      found = tested(steps, index, some)
         .then(|| usize::try_from(offset).ok())
         .flatten();
   });
   found.map(|offset| (offset, offset + 8))
}

/// Whether `reg` is tested as an `Option` tag within 4 steps of `from`, or
/// of its reload after a spill to the stack while it lives (macOS keeps it in a
/// callee-saved register and spills it long after, Windows spills it below
/// `x29`).
fn tested(steps: &[Step], from: usize, reg: Reg) -> bool {
   let within = |from: usize, reg: Reg| {
      for step in steps.iter().skip(from).take(4) {
         if matches!(step.native, Native::Arm64(Insn::Tbz { rt, bit: 0, .. } | Insn::Cbz { rt, .. }) if rt == reg)
         {
            return true;
         }
         if step.writes & 1 << reg != 0 || flow::calls(step) {
            return false;
         }
      }
      false
   };
   let live = |step: &&Step| {
      step.writes & 1 << reg == 0
         && !(flow::calls(step) && Isa::Aarch64.caller_saved() & 1 << reg != 0)
   };
   let frame = |base: Reg| base == 31 || base == 29;
   let spill = steps.iter().skip(from).take_while(live).find_map(|step| {
      match (store(step), step.op) {
         (Some((value, base, offset)), _) if value == reg && frame(base) => {
            Some((base, offset))
         },
         (
            _,
            Op::StorePair {
               values: [first, second],
               base: 31,
               offset,
               size: 8,
            },
         ) => {
            (first == reg)
               .then_some((31, offset))
               .or_else(|| (second == reg).then_some((31, offset + 8)))
         },
         _ => None,
      }
   });
   within(from, reg)
      || spill.is_some_and(|spill| {
         steps.iter().enumerate().skip(from).any(|(at, step)| {
            matches!(load(step), Some((loaded, base, offset))
               if (base, offset) == spill && within(at + 1, loaded))
         })
      })
}

/// The call from `from` on whose return slot holds what is at the stack
/// address `slot` at `steps[at]`, directly or copied through a vector
/// register once, or on macOS through a general register.
fn returned_into(
   ix: &Index<'_>,
   code: &Code,
   from: usize,
   at: usize,
   slot: isize,
   copied: bool,
) -> Option<usize> {
   let sret = ix.isa.slot()?;
   for index in (from..at).rev() {
      let step = &code.steps[index];
      if flow::calls(step) && code.stack(index, sret, 0) == Some(slot) {
         return Some(index);
      }
      if let Some((false, vreg, base, offset)) = vector(ix, step)
         && code.stack(index, base, offset) == Some(slot)
      {
         if copied {
            return None;
         }
         let (load, source) = (from..index).rev().find_map(|earlier| {
            match vector(ix, &code.steps[earlier])? {
               (true, loaded, base, offset) if loaded == vreg => {
                  Some((earlier, code.stack(earlier, base, offset)?))
               },
               _ => None,
            }
         })?;
         return returned_into(ix, code, from, load, source, true);
      }
      if let Op::Store {
         value,
         base,
         offset,
         ..
      } = step.op
         && code.stack(index, base, offset) == Some(slot)
      {
         let Value::Reg(held) = value else {
            return None;
         };
         if copied || store(step).is_none() {
            return None;
         }
         let (copy, source) = (from..index).rev().find_map(|earlier| {
            match load(&code.steps[earlier])? {
               (loaded, base, offset) if loaded == held => {
                  Some((earlier, code.stack(earlier, base, offset)?))
               },
               _ => None,
            }
         })?;
         return returned_into(ix, code, from, copy, source, true);
      }
   }
   None
}

/// A 16-byte vector load or store, `movaps`/`movups` or `ldr`/`str`/`ldp`/`stp`
/// of `q` registers: whether it loads, the vector register, base and offset.
fn vector(ix: &Index<'_>, step: &Step) -> Option<(bool, usize, Reg, isize)> {
   match step.native {
      Native::Arm64(Insn::Other(word)) => {
         let (load, offset) = match word & 0xFFC0_0000 {
            0x3D80_0000 => (false, ((word >> 10) & 0xFFF).cast_signed() as isize * 16),
            0x3DC0_0000 => (true, ((word >> 10) & 0xFFF).cast_signed() as isize * 16),
            0xAD00_0000 | 0xAD40_0000 => {
               let imm = (((word >> 15) & 0x7F) << 25).cast_signed() >> 25;
               (word & 0x40_0000 != 0, imm as isize * 16)
            },
            _ => return None,
         };
         Some((
            load,
            (word & 31) as usize,
            ((word >> 5) & 31) as Reg,
            offset,
         ))
      },
      Native::X86(Mnemonic::Movaps | Mnemonic::Movups) => {
         let insn = decode(ix, step)?;
         let load = insn.op0_kind() == OpKind::Register;
         let (xmm, mem) = if load {
            (insn.op0_register(), 1)
         } else {
            (insn.op1_register(), 0)
         };
         let base = insn.memory_base();
         if insn.op_kind(mem) != OpKind::Memory
            || insn.memory_index() != Register::None
            || !base.is_gpr64()
         {
            return None;
         }
         let offset = isize::try_from(insn.memory_displacement64().cast_signed()).ok()?;
         Some((
            load,
            xmm.number(),
            Reg::try_from(base.number()).ok()?,
            offset,
         ))
      },
      _ => None,
   }
}

/// The one function loading any of `anchors`, an arm64 outlined stub's
/// callers in its place.
fn one_loader<'ix>(ix: &'ix Index<'_>, anchors: &[usize], what: &str) -> Found<Func<'ix>> {
   let funcs = loaders(ix, anchors);
   match funcs[..] {
      [func] => Ok(func),
      _ => Err(format!("{what} matched {} times", funcs.len())),
   }
}

/// The functions loading any of `anchors`, an arm64 outlined stub's callers in
/// its place.
fn loaders<'ix>(ix: &'ix Index<'_>, anchors: &[usize]) -> Vec<Func<'ix>> {
   let mut funcs = anchors
      .iter()
      .flat_map(|&anchor| {
         ix.flat_loaders(anchor..anchor + 1)
            .iter()
            .copied()
            .collect::<Vec<_>>()
      })
      .collect::<Vec<_>>();
   funcs.sort_unstable_by_key(|func| func.start);
   funcs.dedup_by_key(|func| func.start);
   funcs
}

/// Whether x86 functions `first` and `second` run the same instructions up
/// to their first `ret`. ELF builds keep a copy of `Div::child` per crate.
fn same_code(ix: &Index<'_>, first: usize, second: usize) -> bool {
   let body = |start: usize| {
      let func = ix.func(start).ok()?;
      let steps = func.head(0x100);
      let end = steps.iter().position(|step| step.op == Op::Ret)?;
      let local = func.start..func.end;
      let shape = |step: &Step| {
         match step.op {
            Op::Branch(target) | Op::Jump(target) if local.contains(&target) => {
               (Op::Branch(target - func.start), None)
            },
            Op::Other => (Op::Other, decode(ix, step)),
            op => (op, None),
         }
      };
      Some(steps[..end].iter().map(shape).collect::<Vec<_>>())
   };
   matches!(ix.isa, Isa::X86_64 { .. })
      && body(first).is_some_and(|steps| Some(steps) == body(second))
}

fn decode(ix: &Index<'_>, step: &Step) -> Option<Instruction> {
   let code = ix.image.read(step.at, usize::from(step.len))?;
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   (!insn.is_invalid()).then_some(insn)
}

/// Whether `Image::hook_call` can redirect the x86 call `step`.
pub(crate) fn hookable(ix: &Index<'_>, step: &Step) -> bool {
   match ix.image.read(step.at, 2) {
      Some([0xE8, _]) => step.len == 5,
      Some([0xFF, 0x15]) => step.len == 6,
      _ => false,
   }
}

/// The register x86 frame slots are addressed from, `rbp` on Win64.
const fn x86_frame(win64: bool) -> (Reg, Frame) {
   if win64 {
      (5, Frame::Reg(Register::RBP))
   } else {
      (4, Frame::Stack)
   }
}

const fn loaded(step: &Step) -> Option<usize> {
   match step.op {
      Op::Addr { target, .. } | Op::Global { target, .. } => Some(target),
      _ => None,
   }
}

const fn callee(step: &Step) -> Option<usize> {
   match step.op {
      Op::Call(target) => Some(target),
      _ => None,
   }
}

/// `(reg, base, offset)` of an 8-byte load.
const fn load(step: &Step) -> Option<(Reg, Reg, isize)> {
   match step.op {
      Op::Load {
         reg,
         base,
         offset,
         size: 8,
      } => Some((reg, base, offset)),
      _ => None,
   }
}

/// `(value, base, offset)` of an 8-byte register store.
const fn store(step: &Step) -> Option<(Reg, Reg, isize)> {
   match step.op {
      Op::Store {
         value: Value::Reg(value),
         base,
         offset,
         size: 8,
      } => Some((value, base, offset)),
      _ => None,
   }
}
