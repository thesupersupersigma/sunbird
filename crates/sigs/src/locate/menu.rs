//! `MenuItem::Submenu`, which plugin message actions copy for their submenus.

#[cfg(desktop_locators)]
use std::collections::{
   HashMap,
   HashSet,
};

#[cfg(desktop_locators)] use phoenix_hook::image::Image;

use crate::{
   Found,
   index::{
      Index,
      Op,
      Reg,
      Step,
      Value,
   },
};
#[cfg(desktop_locators)]
use crate::{
   index::{
      Func,
      Funcs,
      flow::{
         self,
         Regs,
         Val,
      },
   },
   layout,
   locate::{
      arg_offset,
      clears,
      copies,
      regs_of,
      seeded_steps,
   },
   one,
   only,
};

/// `MenuItem::Submenu`, from the constructor Discord's own submenus ("Create
/// Reminder", "Apps") go through.
#[derive(
   Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct SubmenuLayout {
   pub tag:        u64,
   /// The `Rc<dyn Fn() -> Vec<MenuItem>>` that builds the items on opening,
   /// its vtable in the next word.
   pub builder:    usize,
   /// A word the constructor sets to `kind_value` past the builder.
   pub kind:       usize,
   pub kind_value: u64,
   /// `MenuItemProps`, `props_size` bytes.
   pub props:      usize,
   pub props_size: usize,
}

/// Instructions a constructor runs before its last store: its frame, the
/// label's conversion, the props copy and the variant's words.
const HEAD: usize = 40;

/// Every copy of `MenuItem::submenu(label, builder)` copies the props it built
/// to `out + props`, then stores the tag at `out`, the builder's `Rc` and
/// vtable, and the kind word. On x86-64:
///
/// ```text
/// lea rdi, [rbx + props]; ..; mov ecx, props_size; rep movsb
/// mov qword ptr [rbx], tag
/// mov [rbx + builder], rax
/// lea rax, [rip + vtable]; mov [rbx + builder + 8], rax
/// mov qword ptr [rbx + kind], kind_value
/// ```
///
/// arm64 copies through an outlined stub that loads the length before its
/// `b memcpy`. Every copy must agree.
pub fn submenu(ix: &Index<'_>) -> Found<SubmenuLayout> {
   let sp = ix.isa.sp();
   let len = ix.isa.arg(2).ok_or("ISA has no arg2 register")?;
   let mut found = ix
      .heads(HEAD, |head| shape(head, sp, |_| Some(0)).is_some())
      .iter()
      .filter_map(|func| {
         shape(&func.head(HEAD), sp, |target| {
            // The length goes to memcpy's third argument.
            ix.outlined(target, 4)?.iter().find_map(|step| {
               match step.op {
                  Op::Imm { reg, value } if reg == len => Some(value),
                  _ => None,
               }
            })
         })
      })
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   match found.as_slice() {
      [layout] => Ok(*layout),
      [] => Err("no MenuItem::submenu constructor".to_owned()),
      layouts => {
         Err(format!(
            "MenuItem::submenu constructors disagree: {layouts:x?}"
         ))
      },
   }
}

/// What a store wrote, with constants loaded into a register first (arm64
/// stores them from one) followed through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
   Imm(u64),
   Addr,
   Other,
}

struct Stored {
   /// Its place in the head.
   step:   usize,
   base:   Reg,
   offset: isize,
   word:   Word,
}

/// `(step, base, offset)`: a field's address.
type Field = (usize, Reg, isize);

const fn imm(op: Op) -> Option<u64> {
   match op {
      Op::Imm { value, .. } => Some(value),
      _ => None,
   }
}

/// The head's 8-byte stores and field addresses.
fn trace(head: &[Step]) -> (Vec<Stored>, Vec<Field>) {
   let mut regs = [Word::Other; 32];
   let mut fields: Vec<Field> = Vec::new();
   let mut stores = Vec::new();
   for (index, step) in head.iter().enumerate() {
      let word = |value: Value| {
         match value {
            Value::Imm(imm) => Word::Imm(imm),
            Value::Reg(reg) => regs.get(usize::from(reg)).copied().unwrap_or(Word::Other),
         }
      };
      match step.op {
         Op::Store {
            value,
            base,
            offset,
            size: 8,
         } => {
            stores.push(Stored {
               step: index,
               base,
               offset,
               word: word(value),
            });
         },
         Op::StorePair {
            values,
            base,
            offset,
            size: 8,
         } => {
            for (at, reg) in [offset, offset + 8].into_iter().zip(values) {
               stores.push(Stored {
                  step: index,
                  base,
                  offset: at,
                  word: word(Value::Reg(reg)),
               });
            }
         },
         _ => {},
      }
      for (reg, slot) in regs.iter_mut().enumerate() {
         if step.writes & (1 << reg) != 0 {
            *slot = Word::Other;
         }
      }
      match step.op {
         Op::Imm { reg, value } => {
            if let Some(slot) = regs.get_mut(usize::from(reg)) {
               *slot = Word::Imm(value);
            }
         },
         Op::Addr { reg, .. } => {
            if let Some(slot) = regs.get_mut(usize::from(reg)) {
               *slot = Word::Addr;
            }
         },
         Op::Offset { base, offset, .. } => fields.push((index, base, offset)),
         _ => {},
      }
   }
   (stores, fields)
}

/// `copied` reads the length an outlined copy stub at its address loads.
fn shape(head: &[Step], sp: Reg, copied: impl Fn(usize) -> Option<u64>) -> Option<SubmenuLayout> {
   let (stores, fields) = trace(head);
   let small = |word| matches!(word, Word::Imm(imm) if imm < 0x10);
   let at = |base, offset| {
      stores
         .iter()
         .find(|store| store.base == base && store.offset == offset)
         .map(|store| store.word)
   };
   let tag = stores
      .iter()
      .find(|store| store.offset == 0 && store.base != sp && small(store.word))?;
   let base = tag.base;
   let builder = stores.iter().find(|store| {
      store.base == base
         && store.offset > 0
         && store.word == Word::Other
         && at(base, store.offset + 8) == Some(Word::Addr)
   })?;
   let kind = stores
      .iter()
      .find(|store| store.base == base && store.offset > builder.offset + 8 && small(store.word))?;
   // The props are copied in before the variant's words go on.
   let &(field, _, props) = fields.iter().find(|&&(step, field_base, offset)| {
      step < tag.step && field_base == base && offset > kind.offset
   })?;
   let size = head.get(field + 1..tag.step)?.iter().find_map(|step| {
      match step.op {
         Op::Call(target) | Op::Jump(target) => Some(copied(target)),
         op => imm(op).map(Some),
      }
   })?;
   let word = |word| {
      match word {
         Word::Imm(imm) => Some(imm),
         Word::Addr | Word::Other => None,
      }
   };
   Some(SubmenuLayout {
      tag:        word(tag.word)?,
      builder:    usize::try_from(builder.offset).ok()?,
      kind:       usize::try_from(kind.offset).ok()?,
      kind_value: word(kind.word)?,
      props:      usize::try_from(props).ok()?,
      props_size: usize::try_from(size?).ok()?,
   })
}

/// `MenuItem` and its `Action` variant.
#[cfg(desktop_locators)]
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct MenuLayout {
   pub size:         usize,
   /// `MenuItemProps` inside `MenuItem::Action`.
   pub props:        usize,
   pub props_size:   usize,
   pub action_tag:   u64,
   /// The click handler `Rc<dyn Fn>`, and the word before it Discord zeroes.
   pub on_click:     usize,
   pub on_click_tag: usize,
}

/// What `phoenix.ui.addMessageAction` needs from `MessageContextMenu`: the
/// builder, where its input holds the message and its ids, and the
/// `MenuItem` constructors its items are made with.
#[cfg(desktop_locators)]
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct MessageMenu {
   /// Takes the input by value and returns `Vec<MenuItem>` through its
   /// return slot.
   pub build_fn:               usize,
   /// The input field holding `&Message`.
   pub message:                usize,
   pub message_id_offset:      usize,
   pub channel_id_offset:      usize,
   /// `Message::channel_id`, which the builder's permission check reads.
   pub message_channel_offset: usize,
   /// `props_new(out, &SharedString, ..)`.
   pub props_new:              usize,
   /// `with_id(out, item, ptr, len)`.
   pub with_id:                usize,
   /// `with_icon(out, item, icon)`.
   pub with_icon:              usize,
   /// `with_color(out, item, color)`, which Discord calls with 2 (danger) on
   /// destructive actions.
   pub with_color:             Option<usize>,
   /// `Vec<MenuItem>::push(vec, item)`.
   pub vec_push:               usize,
   /// `MenuItem::Separator`'s tag, from a push of an item that is only a tag.
   pub separator_tag:          Option<u64>,
   pub layout:                 MenuLayout,
}

/// The most common value occurring at least `least` times.
#[cfg(desktop_locators)]
fn most_common(values: impl IntoIterator<Item = usize>, least: usize) -> Option<usize> {
   let mut counts = HashMap::<usize, usize>::new();
   for value in values {
      *counts.entry(value).or_default() += 1;
   }
   counts
      .into_iter()
      .filter(|&(_, count)| count >= least)
      .max_by_key(|&(value, count)| (count, std::cmp::Reverse(value)))
      .map(|(value, _)| value)
}

/// What a register or a store's value holds as a constant, the zero register
/// included.
#[cfg(desktop_locators)]
fn constant(ix: &Index<'_>, regs: &Regs, value: Value) -> Option<u64> {
   match value {
      Value::Imm(imm) => Some(imm),
      Value::Reg(reg) if Some(reg) == ix.isa.zero() => Some(0),
      Value::Reg(reg) => {
         match regs[usize::from(reg)] {
            Val::Imm(imm) => Some(imm),
            _ => None,
         }
      },
   }
}

/// Each 8-byte word a step stores, as `(base, offset, value)`.
#[cfg(desktop_locators)]
fn stored_words(ix: &Index<'_>, step: &Step) -> Vec<(Reg, isize, Value)> {
   match step.op {
      Op::Store {
         value,
         base,
         offset,
         size: 8,
      } => vec![(base, offset, value)],
      Op::StorePair {
         values: [first, second],
         base,
         offset,
         size: 8,
      } => {
         vec![
            (base, offset, Value::Reg(first)),
            (base, offset + 8, Value::Reg(second)),
         ]
      },
      _ => {
         clears(ix, step)
            .filter(|&(.., size)| size == 8)
            .map_or_else(Vec::new, |(base, offset, _)| {
               vec![(base, offset, Value::Imm(0))]
            })
      },
   }
}

/// A `MenuItem::Action` constructor's core, `(props_new, layout)` with the
/// layout's size left 0.
///
/// It builds the props into a stack slot (`props_new`), copies them to `out +
/// props`, zeroes the word before the click handler, stores the handler's
/// `Rc` and vtable, and writes the variant's tag at `out`:
///
/// ```text
/// lea rdi, [out + props]; lea rsi, [props]; mov ecx, props_size; rep movsb
/// and qword ptr [out + on_click - 8], 0
/// mov [out + on_click], rc; lea rax, [vtable]; mov [out + on_click + 8], rax
/// mov qword ptr [out], tag
/// ```
///
/// arm64 copies through `memcpy`, stores the handler with `stp rc, vtable`
/// and the tag with `stp tag, xzr`, which zeroes the same word.
#[cfg(desktop_locators)]
fn action_core(ix: &Index<'_>, core: &Func<'_>) -> Option<(usize, MenuLayout)> {
   let slot = ix.isa.slot()?;
   let steps = seeded_steps(ix, core.flat_steps(), &[(slot, 0)]);
   let regs = regs_of(ix, &steps);
   let props_new = steps.iter().enumerate().find_map(|(at, step)| {
      match (step.op, regs[at][usize::from(slot)]) {
         (Op::Call(callee), value @ Val::Stack(_)) if arg_offset(value).is_none() => Some(callee),
         _ => None,
      }
   })?;
   let (props, props_size) = copies(ix, &steps, &regs).into_iter().find_map(|copy| {
      let props = arg_offset(copy.dest).filter(|&props| props > 0)?;
      Some((usize::try_from(props).ok()?, copy.len))
   })?;
   let mut words = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      for (base, offset, value) in stored_words(ix, step) {
         if let Some(into) = arg_offset(regs[at][usize::from(base)]) {
            words.push((at, into + offset, value));
         }
      }
   }
   let word = |field: isize| words.iter().find(|&&(_, at, _)| at == field);
   let &(tag_at, _, tag) = word(0)?;
   let action_tag = constant(ix, &regs[tag_at], tag).filter(|&tag| tag < 0x10)?;
   let on_click = words.iter().find_map(|&(_, field, value)| {
      let Value::Reg(_) = value else {
         return None;
      };
      let &(vtable_at, _, vtable) = word(field + 8)?;
      let Value::Reg(vtable) = vtable else {
         return None;
      };
      let &(zero_at, _, zero) = word(field - 8)?;
      let handler = field >= 0x10
         && matches!(regs[vtable_at][usize::from(vtable)], Val::Addr(_))
         && constant(ix, &regs[zero_at], zero) == Some(0);
      handler.then_some(field)
   })?;
   let on_click = usize::try_from(on_click).ok()?;
   (on_click + 16 <= props).then_some((props_new, MenuLayout {
      size: 0,
      props,
      props_size,
      action_tag,
      on_click,
      on_click_tag: on_click - 8,
   }))
}

/// The tag of the payload-less `MenuItem` other menus push: the only word
/// stored into the item's stack slot right before the call. Every such push
/// must agree.
#[cfg(desktop_locators)]
fn separator_tag(ix: &Index<'_>, vec_push: &Func<'_>, layout: &MenuLayout) -> Option<u64> {
   const BEFORE: usize = 12;
   let item = ix.isa.arg(1)?;
   let mut tags = Vec::new();
   for caller in vec_push.flat_callers() {
      let steps = caller.flat_steps();
      for (at, step) in steps.iter().enumerate() {
         if step.op != Op::Call(vec_push.start) {
            continue;
         }
         let window = &steps[at.saturating_sub(BEFORE)..=at];
         let regs = regs_of(ix, window);
         let Some(Val::Stack(slot)) = regs.last().map(|regs| regs[usize::from(item)]) else {
            continue;
         };
         let size = isize::try_from(layout.size).unwrap_or(isize::MAX);
         let stores = window
            .iter()
            .enumerate()
            .filter_map(|(index, step)| {
               let (base, offset, size_of, value) = match step.op {
                  Op::Store {
                     value,
                     base,
                     offset,
                     size,
                  } => (base, offset, size, value),
                  Op::StorePair {
                     values: [first, _],
                     base,
                     offset,
                     size,
                  } => (base, offset, size * 2, Value::Reg(first)),
                  _ => return None,
               };
               let Val::Stack(from) = regs[index][usize::from(base)] else {
                  return None;
               };
               let field = from + offset - slot;
               (0..size)
                  .contains(&field)
                  .then_some((index, field, size_of, value))
            })
            .collect::<Vec<_>>();
         if let [(index, 0, 8, value)] = stores[..]
            && let Some(tag) = constant(ix, &regs[index], value)
            && tag < 0x10
            && tag != layout.action_tag
         {
            tags.push(tag);
         }
      }
   }
   tags.sort_unstable();
   tags.dedup();
   match tags[..] {
      [tag] => Some(tag),
      _ => None,
   }
}

/// [`MessageMenu`], from the one builder that loads the bare
/// `MessageContextMenu` name.
///
/// - The builder clones the message out of its input (`&input.message` into the
///   first argument, then a call), and reads the input's channel and message
///   ids as adjacent words.
/// - Soon after the name, a permission check reads `&message.channel_id` into
///   its second argument.
/// - Its items are built `label -> MenuItem::new::<F> -> with_id(ptr, len) ->
///   [with_icon(icon)] -> [with_color(2)] -> push`, and each
///   `MenuItem::new::<F>` reaches an `Action` core a few small calls down.
#[cfg(desktop_locators)]
#[expect(clippy::too_many_lines, reason = "one pass per located part")]
pub fn message_context_menu(ix: &Index<'_>) -> Found<MessageMenu> {
   const HEAD: usize = 64;
   const ANCHOR: usize = 40;
   const CHECK: usize = 32;
   const SMALL: usize = 0x400;
   const DEPTH: usize = 3;
   let input = ix.isa.slot_arg(0).ok_or("ISA has no input register")?;
   let (Some(first), Some(second)) = (ix.isa.arg(0), ix.isa.arg(1)) else {
      return Err("ISA has no argument registers".to_owned());
   };
   let (Some(value), Some(len)) = (ix.isa.slot_arg(1), ix.isa.slot_arg(2)) else {
      return Err("ISA has no setter argument registers".to_owned());
   };
   let sites = ix
      .text(b"MessageContextMenu")
      .into_iter()
      .flat_map(|hit| ix.loads_of(hit..hit + 1))
      .map(|(site, _)| site)
      .collect::<Vec<_>>();
   let mut builders = sites
      .iter()
      .filter_map(|&site| ix.function(site))
      .map(|func| func.start)
      .collect::<Vec<_>>();
   builders.sort_unstable();
   builders.dedup();
   let build = ix.func(one("MessageContextMenu builder", &builders)?)?;
   let steps = build.flat_steps();

   let head = &steps[..steps.len().min(HEAD)];
   let mut message = None;
   let mut loaded = Vec::new();
   let mut index = 0;
   flow::follow(ix.isa, head, input, |step, holds| {
      let at = index;
      index += 1;
      let fields = 0x20..0x400;
      match step.op {
         Op::Offset { reg, base, offset }
            if reg == first && holds(base) && fields.contains(&offset) && message.is_none() =>
         {
            let clones = head[at + 1..].iter().take(3).any(flow::calls);
            message = clones.then_some(offset);
         },
         Op::Load {
            base,
            offset,
            size: 8,
            ..
         } if holds(base) && fields.contains(&offset) => loaded.push(offset),
         Op::LoadPair {
            base,
            offset,
            size: 8,
            ..
         } if holds(base) && fields.contains(&offset) => loaded.extend([offset, offset + 8]),
         _ => {},
      }
   });
   let message = message.ok_or("MessageContextMenu message field not found")?;
   let channel_id_offset = loaded
      .iter()
      .find_map(|&offset| {
         loaded
            .iter()
            .find(|&&other| other.abs_diff(offset) == 8)
            .map(|&other| other.min(offset))
      })
      .ok_or("MessageContextMenu id loads not found")?;

   let anchor = steps
      .iter()
      .position(|step| sites.contains(&step.at))
      .ok_or("MessageContextMenu name load not decoded")?;
   let message_channel_offset = steps[anchor..steps.len().min(anchor + ANCHOR)]
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(callee) => ix.func(callee).ok(),
            _ => None,
         }
      })
      .find_map(|check| {
         let mut head = check.flat_steps();
         head.truncate(CHECK);
         head.iter().find_map(|step| {
            match step.op {
               Op::Offset { reg, base, offset }
                  if reg == second && base != ix.isa.sp() && (0x100..=0x300).contains(&offset) =>
               {
                  Some(offset)
               },
               _ => None,
            }
         })
      })
      .ok_or("MessageContextMenu channel_id offset not found")?;

   let regs = regs_of(ix, &steps);
   let calls = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         match step.op {
            Op::Call(callee) => Some((at, callee)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let id_calls = calls.iter().filter_map(|&(at, callee)| {
      let named = matches!(regs[at][usize::from(value)], Val::Addr(_))
         && matches!(regs[at][usize::from(len)], Val::Imm(1..64));
      named.then_some(callee)
   });
   let with_id = most_common(id_calls, 3).ok_or("MenuItem::with_id not found")?;
   // `with_icon` keeps the icon as a `u16` first thing.
   let stores_icon = |callee: usize| {
      ix.func(callee).is_ok_and(|func| {
         func.flat_steps().iter().take(8).any(|step| {
            matches!(step.op, Op::Store {
               value: Value::Reg(stored),
               size: 2,
               ..
            } if stored == value)
         })
      })
   };
   let icon_calls = calls.iter().filter_map(|&(at, callee)| {
      matches!(regs[at][usize::from(value)], Val::Imm(_)).then_some(callee)
   });
   let mut icon_targets = icon_calls.collect::<Vec<_>>();
   icon_targets.retain(|&callee| stores_icon(callee));
   let with_icon = most_common(icon_targets, 2).ok_or("MenuItem::with_icon not found")?;
   let after_icon = calls
      .windows(2)
      .filter_map(|pair| (pair[0].1 == with_icon).then_some(pair[1].1));
   let vec_push = most_common(after_icon, 3).ok_or("Vec<MenuItem>::push not found")?;
   let push = ix.func(vec_push)?;
   let push_steps = push.flat_steps();
   let size = copies(ix, &push_steps, &regs_of(ix, &push_steps))
      .first()
      .map(|copy| copy.len)
      .ok_or("Vec<MenuItem>::push copy not found")?;

   // `with_color` sits between `with_icon` and `push`, called with 2.
   let mut setters = HashMap::<usize, bool>::new();
   for window in calls.windows(3) {
      let [(_, icon), (at, setter), (_, pushed)] = *window else {
         continue;
      };
      if icon != with_icon || pushed != vec_push || setter == with_icon {
         continue;
      }
      let danger = regs[at][usize::from(value)] == Val::Imm(2);
      *setters.entry(setter).or_insert(true) &= danger;
   }
   let with_color = match setters
      .into_iter()
      .filter_map(|(setter, danger)| danger.then_some(setter))
      .collect::<Vec<_>>()[..]
   {
      [only] => Some(only),
      _ => None,
   };

   let mut decoded = Vec::new();
   let mut seen = HashSet::new();
   let mut frontier = calls.iter().map(|&(_, callee)| callee).collect::<Vec<_>>();
   for _ in 0..DEPTH {
      let mut next = Vec::new();
      for callee in frontier {
         let Some(func) = ix
            .func(callee)
            .ok()
            .filter(|func| func.size() <= SMALL && seen.insert(func.start))
         else {
            continue;
         };
         match action_core(ix, &func) {
            Some(core) => decoded.push(core),
            None => next.extend(func.calls()),
         }
      }
      frontier = next;
   }
   // A constructor of another shape may decode too, so most must agree.
   let key = |(props_new, core): &(usize, MenuLayout)| {
      (
         *props_new,
         core.props,
         core.props_size,
         core.action_tag,
         core.on_click,
      )
   };
   let mut votes = HashMap::<_, usize>::new();
   for found in &decoded {
      *votes.entry(key(found)).or_default() += 1;
   }
   let winner = votes
      .iter()
      .max_by_key(|&(_, &count)| count)
      .filter(|&(_, &count)| count >= 2 && 2 * count > decoded.len())
      .map(|(&winner, _)| winner)
      .ok_or_else(|| {
         format!(
            "{} MenuItem::new cores decode, no majority agrees",
            decoded.len()
         )
      })?;
   let &(props_new, core) = decoded
      .iter()
      .find(|found| key(found) == winner)
      .ok_or("no MenuItem::new core won")?;
   let layout = MenuLayout { size, ..core };
   let overflows = layout
      .props
      .checked_add(layout.props_size)
      .is_none_or(|end| end > layout.size);
   if overflows || layout.size > layout::SCRATCH_CAP {
      return Err(format!("MenuItem layout doesn't fit: {layout:x?}"));
   }
   Ok(MessageMenu {
      build_fn: build.start,
      message: usize::try_from(message).map_err(|err| err.to_string())?,
      message_id_offset: usize::try_from(channel_id_offset + 8).map_err(|err| err.to_string())?,
      channel_id_offset: usize::try_from(channel_id_offset).map_err(|err| err.to_string())?,
      message_channel_offset: usize::try_from(message_channel_offset)
         .map_err(|err| err.to_string())?,
      props_new,
      with_id,
      with_icon,
      with_color,
      vec_push,
      separator_tag: separator_tag(ix, &push, &layout),
      layout,
   })
}

/// `drop_in_place::<MenuItem>`, which lets a menu leave out items it built.
///
/// The user and channel menus (the builders loading `GroupDMUserContextMenu`
/// and `COPY_ID_THREAD`) hand their items to a tidy-up that drops each
/// separator it doesn't keep, right after testing the item's tag:
///
/// ```text
/// cmp dword ptr [item], separator_tag; jne keep
/// mov rcx, <the item's copy on the stack>; call drop
/// ```
///
/// The drop is the callee that passes `&item.props` on, which only
/// `MenuItem::Action`'s arm does, and every match must agree.
#[cfg(desktop_locators)]
pub fn item_drop(ix: &Index<'_>, layout: &MenuLayout) -> Found<usize> {
   only(
      tidies(ix, layout)
         .into_iter()
         .map(|(_, drop)| drop)
         .collect(),
      "MenuItem drop",
   )
}

/// Each `(tidy-up, drop)` [`item_drop`] finds.
#[cfg(desktop_locators)]
fn tidies(ix: &Index<'_>, layout: &MenuLayout) -> Vec<(usize, usize)> {
   const ANCHORS: [&[u8]; 2] = [b"GroupDMUserContextMenu", b"COPY_ID_THREAD"];
   let mut tidies = ANCHORS
      .iter()
      .flat_map(|anchor| {
         ix.literal(anchor)
            .iter()
            .flat_map(Func::calls)
            .collect::<Vec<_>>()
      })
      .collect::<Vec<_>>();
   tidies.sort_unstable();
   tidies.dedup();
   tidies
      .into_iter()
      .flat_map(|tidy| {
         tidy_drops(ix, layout, tidy)
            .into_iter()
            .map(move |drop| (tidy, drop))
      })
      .collect()
}

/// The drops `tidy` calls on an item right after testing its tag for a
/// separator: none when it's no tidy-up.
#[cfg(desktop_locators)]
fn tidy_drops(ix: &Index<'_>, layout: &MenuLayout, tidy: usize) -> Vec<usize> {
   const TIDY: usize = 0x1000;
   const NEAR: usize = 6;
   const DROP: usize = 0x400;
   let (Some(item), Ok(props)) = (ix.isa.arg(0), isize::try_from(layout.props)) else {
      return Vec::new();
   };
   let drops_props = |callee: usize| {
      ix.func(callee)
         .ok()
         .filter(|func| func.size() <= DROP)
         .is_some_and(|func| {
            let steps = seeded_steps(ix, func.flat_steps(), &[(item, 0)]);
            let regs = regs_of(ix, &steps);
            steps.iter().zip(&regs).any(|(step, regs)| {
               matches!(step.op, Op::Call(_)) && arg_offset(regs[usize::from(item)]) == Some(props)
            })
         })
   };
   let mut found = Vec::new();
   let Some(func) = ix.func(tidy).ok().filter(|func| func.size() <= TIDY) else {
      return found;
   };
   let steps = func.flat_steps();
   let regs = regs_of(ix, &steps);
   for (at, step) in steps.iter().enumerate() {
      let (Op::Cmp { value, .. }
      | Op::CmpMem {
         offset: 0, value, ..
      }) = step.op
      else {
         continue;
      };
      if value >= 0x10 || value == layout.action_tag {
         continue;
      }
      for near in at + 1..steps.len().min(at + 1 + NEAR) {
         if let Op::Call(callee) = steps[near].op
            && matches!(regs[near][usize::from(item)], Val::Stack(_))
            && drops_props(callee)
         {
            found.push(callee);
         }
      }
   }
   found
}

/// A chat menu's builder, how many integer arguments it takes, and the
/// tidy-up it hands its `Vec<MenuItem>` to.
#[derive(
   Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ChatBuilder {
   pub func: usize,
   pub args: usize,
   /// `(out, &mut Vec<MenuItem>)`, which drops doubled and end separators.
   pub tidy: usize,
}

/// The menus of server channels, group DMs and users, which each build a
/// `Vec<MenuItem>` and hand it to a tidy-up.
#[derive(
   Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ChatMenus {
   /// Channels, threads and categories in a server: `(out, channel_id, ..)`.
   pub channel:  ChatBuilder,
   /// Group DM rows: `(out, channel_id, ..)`.
   pub group_dm: ChatBuilder,
   /// Users anywhere, DM rows included: `(out, user_id, ..)`.
   pub user:     ChatBuilder,
   /// The user menu's argument pointing at its input.
   pub input:    usize,
   /// Where the input holds the DM channel's id, an `Option<ChannelId>`'s
   /// payload, the tag in the word before it.
   pub dm:       usize,
}

/// The chat menu builders, by the strings only they load among the functions
/// calling a tidy-up like the one [`item_drop`] walks, and the ids they take.
///
/// The channel and group DM builders take their channel's id by value as
/// their first argument after the return slot, which both pass on unchanged
/// to the same callees (mute state, read state). The user builder hands its
/// input's DM channel to one of those callees, and its user id to the row
/// that opens a DM ("message-user"). x86-64 only.
#[cfg(desktop_locators)]
pub fn chat_menus<'ix>(ix: &'ix Index<'ix>, layout: &MenuLayout) -> Found<ChatMenus> {
   if !matches!(ix.isa, crate::index::Isa::X86_64 { .. }) {
      return Err("chat menus are only decoded on x86-64".to_owned());
   }
   // Some menus reach their tidy-up through a lone `jmp` shared with others.
   let past_thunk = |at: usize| {
      ix.image
         .read(at, 5)
         .filter(|code| code[0] == 0xE9)
         .and_then(|code| {
            isize::try_from(i32::from_le_bytes([code[1], code[2], code[3], code[4]])).ok()
         })
         .and_then(|rel| (at + 5).checked_add_signed(rel))
         .unwrap_or(at)
   };
   // 2383 builds the tidy-up twice: the user menu calls one copy, the channel
   // and group DM menus the other.
   let tidy_of = |func: &Func<'_>| {
      let mut callees = func.calls().into_iter().map(past_thunk).collect::<Vec<_>>();
      callees.sort_unstable();
      callees.dedup();
      callees.retain(|&callee| !tidy_drops(ix, layout, callee).is_empty());
      callees
   };
   let builder = |funcs: Funcs<'ix>, what: &str| -> Found<(Func<'ix>, ChatBuilder)> {
      let (start, tidy) = only(
         funcs
            .iter()
            .filter_map(|func| {
               match tidy_of(func)[..] {
                  [tidy] => Some((func.start, tidy)),
                  _ => None,
               }
            })
            .collect(),
         what,
      )?;
      let func = ix.func(start)?;
      let args = crate::locate::stack_arity(ix, &func).unwrap_or(4);
      if args > CHAT_ARGS {
         return Err(format!("{what} {start:#x} takes {args} arguments"));
      }
      Ok((func, ChatBuilder {
         func: start,
         args,
         tidy,
      }))
   };
   let (channel, channel_at) = builder(ix.literal(b"COPY_ID_THREAD"), "channel menu")?;
   let (group_dm, group_dm_at) = builder(
      ix.literal(b"EDIT_GDM").and(&ix.literal(b"LEAVE_GROUP_DM")),
      "group DM menu",
   )?;
   let (user, user_at) = builder(ix.literal(b"GroupDMUserContextMenu"), "user menu")?;

   let id = ix.isa.arg(1).ok_or("ISA has no argument registers")?;
   let shared = calls_with(ix, &channel.steps(), id)
      .intersection(&calls_with(ix, &group_dm.steps(), id))
      .copied()
      .collect::<HashSet<_>>();
   if shared.is_empty() {
      return Err("the channel and group DM menus pass their id to no shared callee".to_owned());
   }
   let steps = user.steps();
   let (input, dm) = user_dm(ix, &steps, user_at.args, &shared)?;
   if !message_row_takes(ix, &steps, id) {
      return Err(format!(
         "user menu {:#x}: its Message row doesn't take the user id",
         user.start
      ));
   }
   Ok(ChatMenus {
      channel: channel_at,
      group_dm: group_dm_at,
      user: user_at,
      input,
      dm,
   })
}

/// The most arguments a chat menu detour forwards: 4 registers and 4 stack
/// words.
#[cfg(desktop_locators)]
const CHAT_ARGS: usize = 8;

/// The callees `steps` call with `value`, as it was on entry, in the first
/// argument after the return slot.
#[cfg(desktop_locators)]
fn calls_with(ix: &Index<'_>, steps: &[Step], value: Reg) -> HashSet<usize> {
   let mut callees = HashSet::new();
   let Some(id) = ix.isa.arg(1) else {
      return callees;
   };
   flow::follow(ix.isa, steps, value, |step, holds| {
      if let Op::Call(callee) = step.op
         && holds(id)
      {
         callees.insert(callee);
      }
   });
   callees
}

/// The user menu's input argument and the offset of the DM channel id in it:
/// the field it passes to one of `shared`, the callees taking a channel id.
#[cfg(desktop_locators)]
fn user_dm(
   ix: &Index<'_>,
   steps: &[Step],
   args: usize,
   shared: &HashSet<usize>,
) -> Found<(usize, usize)> {
   let regs = regs_of(ix, steps);
   let first = crate::locate::first_stack_arg(ix.isa);
   let width = isize::try_from(ix.image.pointer_width).map_err(|err| err.to_string())?;
   let in_regs = (0..CHAT_ARGS)
      .take_while(|&n| ix.isa.arg(n).is_some())
      .count();
   // Where each argument is first in a register: on entry, or once loaded
   // from its stack slot.
   let pointers = |input: usize| {
      ix.isa.arg(input).map_or_else(
         || {
            let slot = first + isize::try_from(input - in_regs).unwrap_or(isize::MAX) * width;
            steps
               .iter()
               .zip(&regs)
               .enumerate()
               .filter_map(|(at, (step, regs))| {
                  match step.op {
                     Op::Load {
                        reg,
                        base,
                        offset,
                        size: 8,
                     } if matches!(regs[usize::from(base)], Val::Stack(sp) if sp + offset == slot) => {
                        Some((at + 1, reg))
                     },
                     _ => None,
                  }
               })
               .collect()
         },
         |reg| vec![(0, reg)],
      )
   };
   let mut found = Vec::new();
   for input in 2..args {
      for (from, pointer) in pointers(input) {
         let mut fields = Vec::new();
         let mut at = from;
         flow::follow(ix.isa, &steps[from..], pointer, |step, holds| {
            at += 1;
            if let Op::Load {
               reg,
               base,
               offset,
               size: 8,
            } = step.op
               && holds(base)
               && let Ok(offset) = usize::try_from(offset)
            {
               fields.push((at, reg, offset));
            }
         });
         for (after, reg, offset) in fields {
            // An `Option<ChannelId>`, its tag in the word before.
            if offset >= 8 && !calls_with(ix, &steps[after..], reg).is_disjoint(shared) {
               found.push((input, offset));
            }
         }
      }
   }
   only(found, "user menu DM channel")
}

/// Whether the user menu's "message-user" row, which opens a DM with the
/// user, is built just after a call taking `id` as it was on entry.
#[cfg(desktop_locators)]
fn message_row_takes(ix: &Index<'_>, steps: &[Step], id: Reg) -> bool {
   /// How many steps before the row's id its constructor runs.
   const NEAR: usize = 12;
   let Some(row) = ix.isa.arg(2) else {
      return false;
   };
   let message_user = ix.text(b"message-user");
   let Some(opens_dm) = steps.iter().position(
      |step| matches!(step.op, Op::Addr { target, .. } if message_user.contains(&target)),
   ) else {
      return false;
   };
   let mut captures = HashSet::new();
   flow::follow(ix.isa, steps, id, |step, holds| {
      if matches!(step.op, Op::Call(_)) && holds(row) {
         captures.insert(step.at);
      }
   });
   steps[opens_dm.saturating_sub(NEAR)..opens_dm]
      .iter()
      .any(|step| captures.contains(&step.at))
}

/// Mana's icon names in id order: a `MenuItem`'s icon is the index of its
/// name in this list.
///
/// The icon table pairs each name with `icons/<Name>.svg`, and the ids are
/// the names sorted, which Discord's own menu icons (`Copy` 0x99, `Id` 0x15b,
/// `Link` 0x177, `Trash` 0x280 on 2026-11 builds) confirm. Linux builds share
/// 46 of the paths with other strings outside the table's run, so every path
/// in the image counts.
#[cfg(desktop_locators)]
pub fn icon_names(image: &Image<'_>) -> Found<Vec<String>> {
   /// The longest name read.
   const NAME: usize = 128;
   let mut names = image
      .find_bytes_iter(b"icons/")
      .filter_map(|at| {
         let rest = image.read(at + 6, NAME)?;
         let end = rest.iter().position(|byte| !byte.is_ascii_alphanumeric())?;
         // `Name.secondary.svg` is a second layer of `Name`, with no id.
         (end > 0 && rest[end..].starts_with(b".svg"))
            .then(|| String::from_utf8_lossy(&rest[..end]).into_owned())
      })
      .collect::<Vec<_>>();
   names.sort_unstable();
   names.dedup();
   let has = |name: &str| {
      names
         .binary_search_by(|probe| probe.as_str().cmp(name))
         .is_ok()
   };
   if names.len() < 100 || !["Copy", "Id", "Link", "Trash"].into_iter().all(has) {
      return Err(format!("icon table holds {} names", names.len()));
   }
   Ok(names)
}
