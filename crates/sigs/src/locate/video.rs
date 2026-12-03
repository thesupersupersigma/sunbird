//! The software video decoders Linux playback allows under its hardware ones.

use iced_x86::Mnemonic;
use phoenix_hook::{
   arm64::Insn,
   image::Image,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Step,
      flow::{
         self,
         Val,
      },
   },
   locate::{
      CodePatch,
      arm64_b,
   },
   one,
};

/// The allowed `(plugin, element)` fallbacks, in Discord's order. Newer
/// builds dropped `vp9dec`.
const FALLBACKS: [&[(&[u8], &[u8])]; 2] = [
   &[
      (b"vpx", b"vp8dec"),
      (b"vpx", b"vp9dec"),
      (b"dav1d", b"dav1ddec"),
   ],
   &[(b"vpx", b"vp8dec"), (b"dav1d", b"dav1ddec")],
];
/// The other table `contains` checks: the demuxers, parsers and audio
/// decoders playback allows.
const ALLOWLIST_LEN: u64 = 22;
/// A `(&str, &str)`: two pointer and length pairs.
const ENTRY: usize = 32;

/// The fallback table and the `<[(&str, &str)]>::contains` that checks a
/// `GStreamer` `(plugin, element)` against it.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct VideoFallbacks {
   /// `[(plugin, element); N]`, ending in `("dav1d", "dav1ddec")`.
   pub table:    usize,
   /// `fn(key: &(&str, &str), table, len) -> bool`.
   pub contains: usize,
}

/// The table and `contains`.
///
/// Every check of the table loads it into the second argument with its length
/// in the third, then calls `contains`. Every caller of `contains` passes that
/// length or the allowlist's 22, so the hook lands on the playback allowlist's
/// check alone.
pub fn video_fallbacks(ix: &Index<'_>) -> Found<VideoFallbacks> {
   let (table, len) = fallback_table(ix.image)?;
   let len = Val::Imm(len as u64);
   let checks = calls_passing(ix, ix.loaders(table..table + 1), |passed| {
      passed == Val::Addr(table)
   })?;
   if checks.is_empty() {
      return Err(format!(
         "no call passes the video fallback table {table:#x}"
      ));
   }
   let mut callees = checks
      .iter()
      .map(|call| {
         if call.len == len {
            Ok(call.callee)
         } else {
            Err(format!(
               "{:#x} checks the video fallbacks with length {:?}",
               call.site, call.len
            ))
         }
      })
      .collect::<Found<Vec<_>>>()?;
   callees.sort_unstable();
   callees.dedup();
   let contains = one("video fallback contains", &callees)?;
   let sites = ix.call_sites(contains);
   // Every table check is one of these calls, so the constraint below covers
   // them rather than an empty list.
   if let Some(missing) = checks.iter().find(|call| !sites.contains(&call.site)) {
      return Err(format!(
         "{:#x} is no call site of {contains:#x}",
         missing.site
      ));
   }
   // ELF arm64 reaches `contains` through a linker veneer, whose callers hold
   // the calls.
   let flat = ix.func(contains)?.flat_call_sites();
   let mut users = flat
      .iter()
      .filter_map(|&site| ix.function(site))
      .collect::<Vec<_>>();
   users.sort_unstable_by_key(|func| func.start);
   users.dedup_by_key(|func| func.start);
   let calls = calls_passing(ix, users, |_| true)?
      .into_iter()
      .filter(|call| call.callee == contains)
      .collect::<Vec<_>>();
   if calls.len() != flat.len() {
      return Err(format!(
         "{} of {contains:#x}'s {} calls decode",
         calls.len(),
         flat.len()
      ));
   }
   if let Some(other) = calls.iter().find(|call| {
      call.len != len && call.len != Val::Imm(ALLOWLIST_LEN)
   }) {
      return Err(format!(
         "{:#x} calls {contains:#x} with length {:?}, not an allowlist check",
         other.site, other.len
      ));
   }
   crate::locate::entry_hookable(ix, contains)?;
   Ok(VideoFallbacks {
      table,
      contains,
   })
}

/// The `[(&str, &str); N]` holding one of [`FALLBACKS`] and its length, found
/// through its relocated string slices.
fn fallback_table(image: &Image<'_>) -> Found<(usize, usize)> {
   // The length is checked before the read, since a slot that isn't a slice
   // can hold any length and `Image::read` adds it to the offset unchecked.
   let holds = |slot: usize, text: &[u8]| {
      image.read_usize(slot + 8) == Some(text.len())
         && image
            .read_usize(slot)
            .and_then(|ptr| image.read(ptr, text.len()))
            == Some(text)
   };
   let is_table = |table: usize, entries: &[(&[u8], &[u8])]| {
      entries.iter().enumerate().all(|(index, &(plugin, element))| {
         let entry = table + index * ENTRY;
         holds(entry, plugin) && holds(entry + 16, element)
      })
   };
   let slots = image
      .find_data(b"dav1ddec")
      .into_iter()
      .flat_map(|name| image.pointers_to(name))
      .collect::<Vec<_>>();
   let mut tables = FALLBACKS
      .iter()
      .flat_map(|entries| {
         let last = (entries.len() - 1) * ENTRY + 16;
         slots
            .iter()
            .filter_map(move |slot| slot.checked_sub(last))
            .filter(|&table| is_table(table, entries))
            .map(|table| (table, entries.len()))
      })
      .collect::<Vec<_>>();
   tables.sort_unstable();
   tables.dedup();
   one("video fallback table", &tables)
}

/// A direct call and what its third argument, the length, holds.
struct Check {
   site:   usize,
   callee: usize,
   len:    Val,
}

/// The direct calls in `funcs` whose second argument passes `keep`.
fn calls_passing<'ix>(
   ix: &'ix Index<'ix>,
   funcs: impl IntoIterator<Item = Func<'ix>>,
   keep: impl Fn(Val) -> bool,
) -> Found<Vec<Check>> {
   let table_arg = ix.isa.arg(1).ok_or("no register for the table")?;
   let len_arg = ix.isa.arg(2).ok_or("no register for the length")?;
   let mut checks = Vec::new();
   for func in funcs {
      flow::walk(ix.isa, &func.flat_steps(), |_, step, regs| {
         let Op::Call(callee) = step.op else {
            return;
         };
         if keep(regs[usize::from(table_arg)]) {
            checks.push(Check {
               site: step.at,
               callee,
               len: regs[usize::from(len_arg)],
            });
         }
      });
   }
   Ok(checks)
}

/// The branch before the clip pipeline's `vapostproc` lookup that skips it,
/// and the patch taking it always.
///
/// With Mesa's radeonsi, `vapostproc` fails every frame after the first with
/// `vaBeginPicture: invalid VASurfaceID` (build 2233), freezing the clip. A
/// failed lookup tests the returned pointer (`je` on x86, `cbz x0` on arm64)
/// and branches where the skip goes. arm64 loads the name in a stub the
/// builder calls.
pub fn va_scaler(ix: &Index<'_>) -> Found<CodePatch> {
   const BEFORE: usize = 4;
   const AFTER: usize = 6;
   const STUB: usize = 4 * 4;
   let mut sites = Vec::new();
   for text in ix.text(b"\0vapostproc\0") {
      for (site, _) in ix.loads_of(text + 1..text + 2) {
         sites.push(site);
         if let Some(stub) = ix.function(site).filter(|func| func.size() <= STUB) {
            sites.extend(ix.call_sites(stub.start));
         }
      }
   }
   let skips_lookup = |step: &Step| {
      match step.native {
         Native::X86(mnemonic) => mnemonic == Mnemonic::Jne,
         _ => matches!(step.op, Op::Branch(_)),
      }
   };
   let lookup_failed = |step: &Step| {
      match step.native {
         Native::X86(mnemonic) => mnemonic == Mnemonic::Je,
         Native::Arm64(insn) => {
            matches!(insn, Insn::Cbz {
               rt: 0,
               nonzero: false,
               ..
            })
         },
         Native::Thumb(_) => false,
      }
   };
   let mut skips = sites
      .into_iter()
      .filter_map(|site| {
         let steps = ix.function(site)?.steps();
         let at = steps.iter().position(|step| step.at == site)?;
         let skip = steps[at.saturating_sub(BEFORE)..at]
            .iter()
            .rfind(|step| skips_lookup(step))?;
         let fails = steps[at + 1..steps.len().min(at + 1 + AFTER)]
            .iter()
            .find(|step| lookup_failed(step))?;
         match (skip.op, fails.op) {
            (Op::Branch(target), Op::Branch(failed)) if target == failed => Some((skip.at, target)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   skips.sort_unstable();
   skips.dedup();
   let (site, target) = one("VA scaler lookup", &skips)?;
   if ix.isa == Isa::Aarch64 {
      return CodePatch::at(ix, site, &arm64_b(site, target)?.to_le_bytes());
   }
   // `jne rel8` becomes `jmp rel8`, `jne rel32` a `nop` and `jmp rel32`.
   match ix.image.read(site, 2) {
      Some([0x75, _]) => CodePatch::at(ix, site, &[0xEB]),
      Some([0x0F, 0x85]) => CodePatch::at(ix, site, &[0x90, 0xE9]),
      _ => Err(format!("VA scaler branch at {site:#x} is no jne")),
   }
}
