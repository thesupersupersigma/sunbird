//! Desktop Phoenix's `libdiscord/crates/http` transport.
//!
//! Every REST request passes the one-method `dyn Transport`
//! (`ReqwestTransport::send(&self, req) -> Pin<Box<dyn Future>>`), so hooking
//! `send` and the boxed `SendFuture`'s `poll` sees each request and response.

use std::collections::HashMap;

use phoenix_hook::{
   arm64::{
      Insn,
      thunk_target,
   },
   image::{
      Format,
      Image,
   },
};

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
         Val,
      },
      op,
   },
   locate::{
      arg_offset,
      copies,
      regs_of,
      seeded_steps,
   },
   one,
};

/// Unique error string inside `ReqwestTransport::send` when handed a mobile
/// host-file body.
const HOST_FILE_ANCHOR: &[u8] = b"a host file body needs the host's transport";

/// The size of `http::HeaderMap`, which `send`'s request starts with.
pub const HEADER_MAP_SIZE: usize = 0x60;
/// The size of the request's body enum.
pub const BODY_SIZE: usize = 0x38;
/// The size of a `String`, and of an `http::Method`.
pub const STRING_SIZE: usize = 0x18;
/// The size of `poll`'s result while it carries the body in a `Vec`.
pub const BUFFERED_RESULT_SIZE: usize = 0x80;
/// The size of `poll`'s result once it carries the body as a stream, on
/// build 2233.
pub const STREAMED_RESULT_SIZE: usize = 0x1C8;
/// Where a streamed result keeps its body's kind, then the boxed
/// `dyn Stream`.
pub const STREAMED_BODY: usize = 0x178;

/// Where `send`'s request keeps the fields the runtime reads, after the
/// `http::HeaderMap` it starts with. Builds move them as fields are added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestLayout {
   /// The body enum's tag, followed by its `Bytes`.
   pub body:   usize,
   /// The URL `String`.
   pub url:    usize,
   /// The `http::Method`.
   pub method: usize,
}

/// How `poll` hands back a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResponseLayout {
   /// The whole body in a `Vec`, in a [`BUFFERED_RESULT_SIZE`] result.
   Buffered,
   /// The body as a stream at [`STREAMED_BODY`], read after `poll` returns.
   Streamed {
      /// The `u16` status.
      status: usize,
   },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HttpTransport {
   /// Every `dyn Transport` vtable slot holding `send`, one per codegen unit
   /// that built one.
   pub send_slots:   Vec<usize>,
   pub send_fn:      usize,
   pub request:      RequestLayout,
   /// Every `SendFuture` vtable slot holding `poll`.
   pub poll_slots:   Vec<usize>,
   pub poll_fn:      usize,
   pub response:     Found<ResponseLayout>,
   /// The host's `__rust_alloc(size, align)`, located on x86 only.
   pub host_alloc:   Option<usize>,
   /// The host's `__rust_dealloc(ptr, size, align)`, located on x86 only.
   pub host_dealloc: Option<usize>,
}

/// `send` by the anchor string it loads, its `dyn Transport` slots by value,
/// and the `SendFuture` vtable by the address `send` or a small callee boxing
/// the future loads.
pub fn http_transport(ix: &Index<'_>) -> Found<HttpTransport> {
   let image = ix.image;
   if image.pointer_width != 8 {
      return Err("not a 64-bit image".to_owned());
   }
   let anchor = one("transport anchor", &ix.text(HOST_FILE_ANCHOR))?;
   let send = ix
      .loaders(anchor..anchor + 1)
      .one("transport anchor load")?;
   let request = request_layout(ix, &send.flat_steps())?;
   let send_slots = vtable_slots(image, send.start, 1..=0x2000);
   if send_slots.is_empty() {
      return Err("no Transport vtable holds ReqwestTransport::send".to_owned());
   }
   let (vtable, poll_fn, boxer) = poll_vtable(ix, &send)?;
   let mut poll_slots = vtable_slots(image, poll_fn, 0x100..=0x4000);
   if !poll_slots.contains(&(vtable + 24)) {
      poll_slots.push(vtable + 24);
   }
   let response = ix
      .func(poll_fn)
      .and_then(|poll| response_layout(ix, poll.flat_steps()));
   let (host_alloc, host_dealloc) = match (ix.isa, boxer) {
      (Isa::X86_64 { .. }, Some(boxer)) => x86_allocator(ix, &send, boxer),
      _ => (None, None),
   };
   Ok(HttpTransport {
      send_slots,
      send_fn: send.start,
      request,
      poll_slots,
      poll_fn,
      response,
      host_alloc,
      host_dealloc,
   })
}

/// Every vtable slot holding `method` as its first method, at `vtable + 24`
/// after `[drop, size, align]`, with a size in `sizes`.
pub(crate) fn vtable_slots(
   image: &Image<'_>,
   method: usize,
   sizes: std::ops::RangeInclusive<usize>,
) -> Vec<usize> {
   let mut slots = image
      .pointers_to(method)
      .into_iter()
      .filter(|&slot| {
         let Some(vtable) = slot.checked_sub(24) else {
            return false;
         };
         let (Some(drop_fn), Some(size), Some(align)) = (
            image.read_usize(vtable),
            image.read_usize(vtable + 8),
            image.read_usize(vtable + 16),
         ) else {
            return false;
         };
         image.is_function(drop_fn)
            && sizes.contains(&size)
            && align.is_power_of_two()
            && align <= 64
      })
      .collect::<Vec<_>>();
   slots.sort_unstable();
   slots.dedup();
   slots
}

/// The `SendFuture` vtable a small callee of `send` that boxes the future
/// loads, or else `send` itself, as `(vtable, poll, boxer)`.
fn poll_vtable(ix: &Index<'_>, send: &Func<'_>) -> Found<(usize, usize, Option<usize>)> {
   let image = ix.image;
   let mut boxers = send
      .calls()
      .into_iter()
      .filter(|&callee| image.is_function(callee))
      .filter_map(|callee| ix.func(callee).ok())
      .filter(|func| func.size() <= 0x80)
      .collect::<Vec<_>>();
   boxers.dedup_by_key(|func| func.start);
   for group in [boxers, vec![*send]] {
      let mut found = group
         .iter()
         .flat_map(|func| {
            func.loads().into_iter().filter_map(|vtable| {
               let read = |at: usize| image.read_usize(vtable.checked_add(at)?);
               let (drop_fn, size, align, poll) = (read(0)?, read(8)?, read(16)?, read(24)?);
               (image.is_function(drop_fn)
                  && image.is_function(poll)
                  && (0x100..=0x4000).contains(&size)
                  && align == 8)
                  .then_some((vtable, poll, func.start))
            })
         })
         .collect::<Vec<_>>();
      found.sort_unstable();
      found.dedup_by_key(|&mut (vtable, ..)| vtable);
      match found[..] {
         [] => {},
         [(vtable, poll, boxer)] => {
            return Ok((vtable, poll, (boxer != send.start).then_some(boxer)));
         },
         _ => return Err(format!("{} SendFuture vtable candidates", found.len())),
      }
   }
   Err("SendFuture vtable not found".to_owned())
}

/// What a register or stack slot holds while `send` reads its request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
   /// A pointer to the request field at this offset.
   Field(usize),
   /// The value of the request field at this offset.
   Value(usize),
   /// The stack pointer at entry plus this.
   Frame(isize),
   Imm(u64),
}

impl Held {
   /// Larger displacements are globals or stack slots, not request fields.
   const FIELD_LIMIT: isize = 0x1000;

   fn offset(self, by: isize) -> Option<Self> {
      match self {
         Self::Field(at) if (0..Self::FIELD_LIMIT).contains(&by) => {
            Some(Self::Field(at + by.cast_unsigned()))
         },
         Self::Frame(at) => Some(Self::Frame(at + by)),
         _ => None,
      }
   }

   const fn loaded(self) -> Option<Self> {
      match self {
         Self::Field(at) => Some(Self::Value(at)),
         _ => None,
      }
   }
}

/// Registers, vector registers and frame slots as `send` reads its request.
struct RequestWalk {
   regs:  [Option<Held>; 32],
   vregs: [Option<usize>; 32],
   /// Frame slots a request field's value or pointer was stored to.
   frame: HashMap<isize, Held>,
}

impl RequestWalk {
   fn reg(&self, reg: Reg) -> Option<Held> {
      self.regs[usize::from(reg)]
   }

   /// The request field `reg` points at, directly or through a frame slot a
   /// copy of the field was stored to.
   fn stands_for(&self, reg: Reg) -> Option<usize> {
      match self.reg(reg)? {
         Held::Field(at) => Some(at),
         Held::Frame(slot) => {
            match self.frame.get(&slot)? {
               &Held::Value(at) => Some(at),
               _ => None,
            }
         },
         _ => None,
      }
   }

   fn call(&mut self, isa: Isa) {
      for (at, held) in self.regs.iter_mut().enumerate() {
         if isa.caller_saved() & 1 << at != 0 {
            *held = None;
         }
      }
      self.vregs = [None; 32];
   }

   fn vector(&mut self, moved: VectorMove) {
      let at = self
         .reg(moved.base)
         .and_then(|held| held.offset(moved.offset));
      match (moved.load, moved.len, at) {
         (true, 16, Some(Held::Field(at))) => self.vregs[moved.vreg] = Some(at),
         (true, ..) => self.vregs[moved.vreg] = None,
         (false, len, Some(Held::Frame(slot))) => {
            match self.vregs[moved.vreg] {
               Some(at) if len == 16 => self.frame.insert(slot, Held::Value(at)),
               _ => self.frame.remove(&slot),
            };
         },
         (false, ..) => {},
      }
   }

   fn step(&mut self, isa: Isa, step: &Step) {
      let before = self.regs;
      for (at, held) in self.regs.iter_mut().enumerate() {
         if step.writes & 1 << at != 0 {
            *held = None;
         }
      }
      let of = |reg: Reg| before[usize::from(reg)];
      let at = |base: Reg, offset: isize| of(base)?.offset(offset);
      match step.op {
         Op::Imm { reg, value } => self.set(reg, Some(Held::Imm(value))),
         Op::Move { dst, src } => self.set(dst, of(src)),
         Op::Offset { reg, base, offset } => self.set(reg, at(base, offset)),
         Op::Load {
            reg, base, offset, ..
         } => {
            let held = match at(base, offset) {
               Some(Held::Frame(slot)) => self.frame.get(&slot).copied(),
               held => held.and_then(Held::loaded),
            };
            self.set(reg, held);
         },
         Op::LoadPair {
            regs: [first, second],
            base,
            offset,
            size,
         } => {
            self.set(first, at(base, offset).and_then(Held::loaded));
            self.set(
               second,
               at(base, offset + isize::from(size)).and_then(Held::loaded),
            );
         },
         Op::Store {
            value,
            base,
            offset,
            size,
         } => {
            if let Some(Held::Frame(slot)) = at(base, offset) {
               match value {
                  Value::Reg(value) if size == 8 && value != isa.sp() => {
                     match of(value) {
                        Some(held @ (Held::Field(_) | Held::Value(_))) => {
                           self.frame.insert(slot, held)
                        },
                        _ => self.frame.remove(&slot),
                     };
                  },
                  _ => {
                     self.frame.remove(&slot);
                  },
               }
            }
         },
         _ => {},
      }
      if let Native::Arm64(Insn::Writeback {
         rt,
         rn,
         imm,
         load: true,
      }) = step.native
      {
         let next = at(rn, imm);
         self.set(rn, next);
         self.set(rt, next.and_then(Held::loaded));
      } else if let Some((reg, by)) = step.writeback {
         self.set(reg, at(reg, by));
      }
   }

   fn set(&mut self, reg: Reg, held: Option<Held>) {
      self.regs[usize::from(reg)] = held;
   }
}

/// A 16-byte vector register's load or store, `len` bytes from `base +
/// offset`: x86 `movups`-style moves, arm64 `ldr`/`str` of a `q` register, or
/// its `stp` of two.
#[derive(Clone, Copy)]
struct VectorMove {
   load:   bool,
   vreg:   usize,
   base:   Reg,
   offset: isize,
   len:    usize,
}

/// The vector register `step` moves through memory, or one it overwrites
/// otherwise, as a `VectorMove` of `len` 0.
#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_possible_wrap,
   reason = "each field is masked to its encoded width before the cast"
)]
fn vector_move(image: &Image<'_>, step: &Step) -> Option<VectorMove> {
   match step.native {
      Native::X86(mnemonic) if matches!(step.op, Op::Other) => {
         use iced_x86::{
            Mnemonic,
            OpKind,
            Register,
         };
         let insn = x86_insn(image, step)?;
         let xmm = |op: u32| {
            let reg = insn.op_register(op);
            reg.is_xmm().then(|| reg.number())
         };
         let moves = matches!(
            mnemonic,
            Mnemonic::Movups | Mnemonic::Movaps | Mnemonic::Movdqu | Mnemonic::Movdqa
         );
         let base = Reg::try_from(insn.memory_base().full_register().number()).ok();
         let plain = insn.memory_index() == Register::None && insn.memory_base().is_gpr64();
         let offset = insn.memory_displacement64().cast_signed() as isize;
         match (insn.op0_kind(), insn.op1_kind()) {
            (OpKind::Register, OpKind::Memory) if moves && plain => {
               Some(VectorMove {
                  load: true,
                  vreg: xmm(0)?,
                  base: base?,
                  offset,
                  len: 16,
               })
            },
            (OpKind::Memory, OpKind::Register) if moves && plain => {
               Some(VectorMove {
                  load: false,
                  vreg: xmm(1)?,
                  base: base?,
                  offset,
                  len: 16,
               })
            },
            (OpKind::Register, _) => {
               Some(VectorMove {
                  load:   true,
                  vreg:   xmm(0)?,
                  base:   0,
                  offset: 0,
                  len:    0,
               })
            },
            _ => None,
         }
      },
      Native::Arm64(Insn::Other(word)) => {
         let vreg = (word & 31) as usize;
         let base = ((word >> 5) & 31) as Reg;
         let scaled = (((word >> 10) & 0xFFF) as isize) * 16;
         let unscaled = ((((word >> 12) & 0x1FF) << 23).cast_signed() >> 23) as isize;
         let pair = ((((word >> 15) & 0x7F) << 25).cast_signed() >> 25) as isize * 16;
         let (load, offset, len) = match word {
            _ if word & 0xFFC0_0000 == 0x3D80_0000 => (false, scaled, 16),
            _ if word & 0xFFC0_0000 == 0x3DC0_0000 => (true, scaled, 16),
            _ if word & 0xFFE0_0C00 == 0x3C80_0000 => (false, unscaled, 16),
            _ if word & 0xFFE0_0C00 == 0x3CC0_0000 => (true, unscaled, 16),
            _ if word & 0xFFC0_0000 == 0xAD00_0000 => (false, pair, 32),
            _ => return None,
         };
         Some(VectorMove {
            load,
            vreg,
            base,
            offset,
            len,
         })
      },
      _ => None,
   }
}

fn x86_insn(image: &Image<'_>, step: &Step) -> Option<iced_x86::Instruction> {
   let code = image.read(step.at, usize::from(step.len))?;
   let insn =
      iced_x86::Decoder::with_ip(64, code, step.at as u64, iced_x86::DecoderOptions::NONE).decode();
   (!insn.is_invalid()).then_some(insn)
}

/// The register holding the index of a jump-table load in `step`: x86
/// `movsxd r, [table + index * 4]` or an arm64 register-offset load.
fn table_index(image: &Image<'_>, step: &Step) -> Option<[Reg; 2]> {
   match step.native {
      Native::X86(iced_x86::Mnemonic::Movsxd) => {
         let index = x86_insn(image, step)?.memory_index().full_register();
         if !index.is_gpr64() {
            return None;
         }
         let index = Reg::try_from(index.number()).ok()?;
         Some([index; 2])
      },
      Native::Arm64(Insn::LoadReg { rn, rm, .. }) => Some([rn, rm]),
      Native::Arm64(Insn::Other(word))
         if word & 0x3F20_0C00 == 0x3820_0800 && word & 0x00C0_0000 != 0 =>
      {
         Some([((word >> 5) & 31) as Reg, ((word >> 16) & 31) as Reg])
      },
      _ => None,
   }
}

/// Where `send` keeps its request's fields. It moves the headers out whole
/// right after the call that starts the `reqwest` request from the method and
/// URL, and dispatches on the body's tag through a jump table.
fn request_layout(ix: &Index<'_>, steps: &[Step]) -> Found<RequestLayout> {
   const RCX: Reg = 1;
   const RSI: Reg = 6;
   let isa = ix.isa;
   let (Some(req), Some(len), Some(method_arg), Some(url_arg)) =
      (isa.arg(1), isa.arg(2), isa.slot_arg(1), isa.slot_arg(2))
   else {
      return Err("no argument registers".to_owned());
   };
   let mut walk = RequestWalk {
      regs:  [None; 32],
      vregs: [None; 32],
      frame: HashMap::new(),
   };
   walk.set(req, Some(Held::Field(0)));
   walk.set(isa.sp(), Some(Held::Frame(0)));
   let mut last_call = None;
   let mut method_url = None;
   let mut dispatches = Vec::new();
   for step in steps {
      let copies_headers = |from: Reg, bytes: Reg| {
         walk.reg(from) == Some(Held::Field(0))
            && walk.reg(bytes) == Some(Held::Imm(HEADER_MAP_SIZE as u64))
      };
      let rep_movsb = matches!(step.native, Native::X86(iced_x86::Mnemonic::Movsb))
         && x86_insn(ix.image, step).is_some_and(|insn| insn.has_rep_prefix());
      let headers =
         (rep_movsb && copies_headers(RSI, RCX)) || (flow::calls(step) && copies_headers(req, len));
      if headers && method_url.is_none() {
         method_url = Some(last_call);
      }
      if flow::calls(step) {
         last_call = Some((walk.stands_for(method_arg), walk.stands_for(url_arg)));
         walk.call(isa);
         continue;
      }
      if let Some(index) = table_index(ix.image, step) {
         dispatches.extend(index.into_iter().find_map(|reg| {
            match walk.reg(reg)? {
               Held::Value(at) => Some(at),
               _ => None,
            }
         }));
      }
      if let Some(moved) = vector_move(ix.image, step) {
         walk.vector(moved);
      }
      walk.step(isa, step);
   }

   let Some(Some((Some(method), Some(url)))) = method_url else {
      return Err(format!(
         "the request call takes {method_url:x?}, not a method and URL"
      ));
   };
   dispatches.sort_unstable();
   dispatches.dedup();
   let [body] = dispatches[..] else {
      return Err(format!("{dispatches:#x?} could each be the body's tag"));
   };
   // The runtime takes a reference to each field, so they must not overlap.
   let mut fields = [
      (0, HEADER_MAP_SIZE),
      (body, BODY_SIZE),
      (url, STRING_SIZE),
      (method, STRING_SIZE),
   ];
   fields.sort_unstable();
   if fields
      .windows(2)
      .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
      || fields.iter().any(|&(offset, _)| !offset.is_multiple_of(8))
   {
      return Err(format!(
         "body {body:#x}, url {url:#x} and method {method:#x} overlap"
      ));
   }
   Ok(RequestLayout { body, url, method })
}

/// How `poll` returns its response, from the stores through its result slot:
/// a streamed result stores its body's kind, data and `dyn Stream` vtable at
/// [`STREAMED_BODY`], then the status past them.
fn response_layout(ix: &Index<'_>, steps: Vec<Step>) -> Found<ResponseLayout> {
   let Some(slot) = ix.isa.slot() else {
      return Err("no result slot register".to_owned());
   };
   let steps = seeded_steps(ix, steps, &[(slot, 0)]);
   let regs = regs_of(ix, &steps);
   let mut writes = Vec::<(isize, usize, Val)>::new();
   for copy in copies(ix, &steps, &regs) {
      if let Some(to) = arg_offset(copy.dest) {
         writes.push((to, copy.len, Val::Unknown));
      }
   }
   for (at, step) in steps.iter().enumerate() {
      let into = |base: Reg| arg_offset(regs[at][usize::from(base)]);
      let value = |reg: Reg| regs[at][usize::from(reg)];
      match step.op {
         Op::Store {
            value: written,
            base,
            offset,
            size,
         } => {
            let Some(to) = into(base) else {
               continue;
            };
            let written = match written {
               Value::Reg(reg) => value(reg),
               Value::Imm(imm) => Val::Imm(imm),
            };
            writes.push((to + offset, usize::from(size), written));
         },
         Op::StorePair {
            values,
            base,
            offset,
            size,
         } => {
            let Some(to) = into(base) else {
               continue;
            };
            for (word, reg) in [0, isize::from(size)].into_iter().zip(values) {
               writes.push((to + offset + word, usize::from(size), value(reg)));
            }
         },
         _ => {
            if let Some(moved) = vector_move(ix.image, step)
               && !moved.load
               && let Some(to) = into(moved.base)
            {
               writes.push((to + moved.offset, moved.len, Val::Unknown));
            }
         },
      }
   }
   let size = writes
      .iter()
      .filter_map(|&(at, len, _)| usize::try_from(at).ok().map(|at| at + len))
      .max()
      .unwrap_or(0);
   if size <= BUFFERED_RESULT_SIZE {
      return Ok(ResponseLayout::Buffered);
   }
   let word_at = |at: usize| {
      writes
         .iter()
         .find(|&&(to, len, _)| usize::try_from(to) == Ok(at) && len == 8)
         .map(|&(_, _, value)| value)
   };
   let body = word_at(STREAMED_BODY).is_some()
      && word_at(STREAMED_BODY + 8).is_some()
      && matches!(word_at(STREAMED_BODY + 16), Some(Val::Addr(vtable)) if stream_vtable(ix.image, vtable));
   let mut statuses = writes
      .iter()
      .filter(|&&(_, len, _)| len == 2)
      .filter_map(|&(at, ..)| usize::try_from(at).ok())
      .filter(|&at| at >= STREAMED_BODY + 0x28)
      .collect::<Vec<_>>();
   statuses.sort_unstable();
   statuses.dedup();
   match statuses[..] {
      [status] if body && size <= STREAMED_RESULT_SIZE && status.is_multiple_of(2) => {
         Ok(ResponseLayout::Streamed { status })
      },
      _ => {
         Err(format!(
            "poll writes {size:#x} bytes of its result (stream body {body}, statuses \
             {statuses:#x?})"
         ))
      },
   }
}

/// Whether `vtable` reads as a `dyn Stream`'s: `[drop, size, align,
/// poll_next, size_hint]`.
fn stream_vtable(image: &Image<'_>, vtable: usize) -> bool {
   let read = |at: usize| image.read_usize(vtable.checked_add(at)?);
   let (Some(drop_fn), Some(size), Some(align), Some(poll_next), Some(size_hint)) =
      (read(0), read(8), read(16), read(24), read(32))
   else {
      return false;
   };
   // `size_hint` and `drop` can be leaf functions, which Win64's unwind
   // table leaves out (build 2383's `size_hint` stores and returns).
   image.is_code(drop_fn)
      && image.is_function(poll_next)
      && image.is_code(size_hint)
      && (1..=0x1000).contains(&size)
      && align.is_power_of_two()
      && align <= 64
}

/// The host's `(__rust_alloc, __rust_dealloc)` on arm64, from `alloc_or_oom`.
///
/// Its first call reaches `__rust_alloc`, and `__rust_dealloc` negates the
/// size for its live-bytes counter. It follows `__rust_alloc`, or on newer
/// macOS builds loads the allocator state that `__rust_alloc`'s first callee
/// reads.
pub fn host_allocator(ix: &Index<'_>, alloc_or_oom: usize) -> Found<(usize, usize)> {
   let image = ix.image;
   let first_call = |func: &Func<'_>| {
      func.flat_steps().iter().find_map(|step| {
         match step.op {
            Op::Call(target) if image.is_function(target) => Some(target),
            _ => None,
         }
      })
   };
   let alloc = first_call(&ix.func(alloc_or_oom)?).ok_or("alloc_or_oom calls no allocator")?;
   // `neg x, size` before an add, or on Windows `sub x, x, size` inside the
   // exclusive loop.
   let frees = |start: usize, end: usize| {
      let negates = op::decode(image, ix.isa, start, end).iter().any(|step| {
         let Native::Arm64(Insn::Other(word)) = step.native else {
            return false;
         };
         let in_place = word & 0xFFE0_FC00 == 0xCB00_0000 && word & 0x1F == (word >> 5) & 0x1F;
         word & 0xFFE0_FFE0 == 0xCB00_03E0 || image.format == Format::Pe && in_place
      });
      negates && counts_down(ix, start, end)
   };
   let (_, end) = image
      .function_bounds(alloc)
      .ok_or("__rust_alloc has no bounds")?;
   // Windows links a range extension thunk between the two.
   let after = if thunk_target(image, end).is_some() {
      end + 12
   } else {
      end
   };
   if let Some((next, next_end)) = image.function_bounds(after)
      && next == after
      && frees(next, next_end)
   {
      return Ok((alloc, next));
   }
   // Windows arm64 leaves the gate, a leaf, out of `.pdata`.
   let first_leaf_call = |func: &Func<'_>| {
      func.flat_steps().iter().find_map(|step| {
         match step.op {
            Op::Call(target) if ix.func(target).is_ok() => Some(target),
            _ => None,
         }
      })
   };
   let state = ix
      .func(alloc)
      .ok()
      .as_ref()
      .and_then(first_leaf_call)
      .and_then(|gate| {
         ix.func(gate).ok()?.steps().iter().find_map(|step| {
            match step.op {
               Op::Global {
                  target,
                  store: false,
               } => Some(target),
               _ => None,
            }
         })
      })
      .ok_or_else(|| format!("__rust_alloc {alloc:#x} reads no allocator state"))?;
   let found = ix
      .loaders(state..state + 1)
      .into_iter()
      .filter(|func| frees(func.start, func.end))
      .map(|func| func.start)
      .collect::<Vec<_>>();
   match found[..] {
      [dealloc] => Ok((alloc, dealloc)),
      _ => {
         Err(format!(
            "__rust_alloc {alloc:#x} state {state:#x} has deallocs {found:#x?}"
         ))
      },
   }
}

/// Whether `[start, end)` counts freed bytes down with an atomic: an x86
/// `lock`ed instruction, or on arm64 one in the function or in the outline
/// atomics helper Linux builds reach through a stub and up to two more jumps.
fn counts_down(ix: &Index<'_>, start: usize, end: usize) -> bool {
   let atomic = |step: &Step| {
      matches!(step.op, Op::Atomic { .. })
         || matches!(step.native, Native::X86(_))
            && x86_insn(ix.image, step).is_some_and(|insn| insn.has_lock_prefix())
   };
   let steps = match ix.func(start) {
      Ok(func) if ix.isa == Isa::Aarch64 => func.flat_steps(),
      _ => op::decode(ix.image, ix.isa, start, end),
   };
   steps.iter().any(|step| {
      atomic(step)
         || match step.op {
            Op::Call(target) | Op::Jump(target) if ix.isa == Isa::Aarch64 => {
               let mut target = target;
               for _ in 0..3 {
                  let head = op::decode_head(ix.image, ix.isa, target, target + 12 * 4, 12);
                  let exit = head
                     .iter()
                     .position(|step| matches!(step.op, Op::Ret | Op::Jump(_)))
                     .map_or(head.len(), |at| at + 1);
                  let head = &head[..exit];
                  if head.iter().any(atomic) {
                     return true;
                  }
                  match head.last().map(|step| step.op) {
                     Some(Op::Jump(next)) => target = next,
                     _ => return false,
                  }
               }
               false
            },
            _ => false,
         }
   })
}

/// The host's `(__rust_alloc, __rust_dealloc)` on x86, from `send` and the
/// callee boxing its future, when both hand their implementation the same
/// global allocator static.
fn x86_allocator(ix: &Index<'_>, send: &Func<'_>, boxer: usize) -> (Option<usize>, Option<usize>) {
   let alloc = x86_alloc(ix, boxer);
   let dealloc =
      x86_dealloc(ix, send).or_else(|| alloc.and_then(|alloc| dealloc_sharing(ix, alloc)));
   match (alloc, dealloc) {
      (Some(alloc), Some(dealloc))
         if allocator_static(ix, alloc).is_none()
            || allocator_static(ix, alloc) != allocator_static(ix, dealloc) =>
      {
         (None, None)
      },
      pair => pair,
   }
}

/// The callees of `func`, each once, in call order.
fn callees(ix: &Index<'_>, func: &Func<'_>) -> Vec<usize> {
   let mut seen = Vec::new();
   for callee in func.calls() {
      if ix.image.is_function(callee) && !seen.contains(&callee) {
         seen.push(callee);
      }
   }
   seen
}

/// `func` when it is at most `max` bytes long.
fn small<'ix>(ix: &'ix Index<'ix>, func: usize, max: usize) -> Option<Func<'ix>> {
   ix.function(func).filter(|func| func.size() <= max)
}

/// `__rust_alloc(size, align)`, reached from `boxer`.
///
/// Some call in `boxer` or a small callee passes the future's alignment, a
/// constant 8, in an argument register. Win64 builds make that the call to
/// `__rust_alloc`, System V ones a call to `Layout` wrappers that forward to
/// it, so small callees are followed breadth-first to the first function
/// shaped like `__rust_alloc`: its first call, whether the allocator is set
/// up, is followed by `test al, al`. Bool helpers share that shape, so the
/// first level with any must have exactly one.
fn x86_alloc(ix: &Index<'_>, boxer: usize) -> Option<usize> {
   let boxer = ix.function(boxer)?;
   let mut frontier = Vec::new();
   let window = callees(ix, &boxer)
      .into_iter()
      .filter_map(|callee| small(ix, callee, 0x60));
   for func in std::iter::once(boxer).chain(window) {
      let steps = func.steps();
      let regs = regs_of(ix, &steps);
      for (at, step) in steps.iter().enumerate() {
         let aligned = (0..2)
            .filter_map(|arg| ix.isa.arg(arg))
            .any(|arg| regs[at][usize::from(arg)] == Val::Imm(8));
         if let Op::Call(callee) = step.op
            && aligned
            && ix.image.is_function(callee)
         {
            frontier.push(callee);
         }
      }
   }
   for _ in 0..3 {
      let mut found = frontier
         .iter()
         .copied()
         .filter(|&func| checks_allocator(ix, func))
         .collect::<Vec<_>>();
      found.sort_unstable();
      found.dedup();
      match found[..] {
         [] => {},
         [alloc] => return Some(alloc),
         _ => return None,
      }
      frontier = frontier
         .iter()
         .filter_map(|&func| small(ix, func, 0x60))
         .flat_map(|func| callees(ix, &func))
         .collect();
   }
   None
}

/// Whether the first call in `func` is followed by `test al, al`. Linux
/// builds since 2026-11-26 put a one-byte `ret` shim right before
/// `__rust_alloc`, so the read stops at the function's end.
fn checks_allocator(ix: &Index<'_>, func: usize) -> bool {
   let end = ix
      .image
      .function_bounds(func)
      .map_or(func + 0x20, |(_, end)| end.min(func + 0x20));
   let Some(call) = op::decode_head(ix.image, ix.isa, func, end, 12)
      .into_iter()
      .find(flow::calls)
   else {
      return false;
   };
   let next = call.at + usize::from(call.len);
   op::decode_head(ix.image, ix.isa, next, next + 15, 1)
      .first()
      .and_then(|test| x86_insn(ix.image, test))
      .is_some_and(|test| {
         test.mnemonic() == iced_x86::Mnemonic::Test
            && test.op0_register() == iced_x86::Register::AL
            && test.op1_register() == iced_x86::Register::AL
      })
}

/// Follows `send` to the request builder helper and its leaf `Method::drop`,
/// a tail call `__rust_dealloc(ptr, size, 1)` that sets only the alignment
/// argument. Other leaves end the same way, so the target must also count
/// the freed bytes down.
fn x86_dealloc(ix: &Index<'_>, send: &Func<'_>) -> Option<usize> {
   let align = ix.isa.arg(2)?;
   callees(ix, send)
      .into_iter()
      .filter_map(|callee| small(ix, callee, 0x400))
      .flat_map(|helper| helper.steps())
      .filter_map(|step| {
         match step.op {
            Op::Call(leaf) if ix.image.is_code(leaf) => Some(leaf),
            _ => None,
         }
      })
      .find_map(|leaf| {
         let steps = op::decode(ix.image, ix.isa, leaf, leaf + 0x30);
         steps.iter().enumerate().find_map(|(at, step)| {
            if !matches!(step.op, Op::Imm { reg, value: 1 } if reg == align) {
               return None;
            }
            // A size-optimized leaf may load the pointer between the two.
            let after = step.at + usize::from(step.len);
            steps[at + 1..]
               .iter()
               .take_while(|step| step.at < after + 8)
               .find_map(|step| {
                  match step.op {
                     Op::Jump(dealloc)
                        if ix.image.is_function(dealloc)
                           && counts_down(ix, dealloc, dealloc + 0x40) =>
                     {
                        Some(dealloc)
                     },
                     _ => None,
                  }
               })
         })
      })
}

/// `__rust_dealloc`, from the other allocator shims that load `alloc`'s
/// global allocator static.
///
/// System V builds free request bodies through wrappers [`x86_dealloc`] does
/// not reach. `alloc` hands the global allocator static to its implementation
/// in the first argument, and so does `__rust_dealloc`, without `alloc`'s
/// set-up check and counting the freed bytes down after. Linux build 2233
/// emits the two 0x45 bytes apart, later builds 0x2ce8.
fn dealloc_sharing(ix: &Index<'_>, alloc: usize) -> Option<usize> {
   let global = allocator_static(ix, alloc)?;
   let arg0 = ix.isa.arg(0)?;
   let mut found = ix
      .loads_of(global..global + 1)
      .into_iter()
      .filter(|&(site, _)| {
         op::decode_head(ix.image, ix.isa, site, site + 15, 1)
            .first()
            .is_some_and(|step| matches!(step.op, Op::Addr { reg, .. } if reg == arg0))
      })
      .filter_map(|(site, _)| Some(ix.image.function_bounds(site)?.0))
      .filter(|&func| {
         func != alloc && !checks_allocator(ix, func) && counts_down(ix, func, func + 0x40)
      })
      .collect::<Vec<_>>();
   found.dedup();
   match found[..] {
      [dealloc] => Some(dealloc),
      _ => None,
   }
}

/// The global allocator static an allocator shim hands its implementation:
/// the first address it loads into the first argument register.
fn allocator_static(ix: &Index<'_>, shim: usize) -> Option<usize> {
   let arg0 = ix.isa.arg(0)?;
   op::decode(ix.image, ix.isa, shim, shim + 0x40)
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Addr { reg, target } if reg == arg0 => Some(target),
            _ => None,
         }
      })
}
