use std::sync::OnceLock;

use phoenix_hook::image::Image;
use phoenix_sigs::locate::mana_theme::SceneDraw;

use crate::gpui_theme::geometry::{
   QUAD_SIZE,
   read4,
   repair_quad_partitions,
   scaled_radii,
   write4,
};

static SCENE: OnceLock<SceneDraw> = OnceLock::new();

/// GPUI's `#[repr(C)]` shader structs, verified by `scene_draw`. Each
/// `(radii, bounds)` pair names a `[f32; 4]` corner radii field and the
/// `[x, y, w, h]` bounds that clamp it.
struct Layout {
   size:  usize,
   radii: &'static [(usize, usize)],
}

const QUAD: Layout = Layout {
   size:  QUAD_SIZE,
   radii: &[(128, 8)],
};
/// `corner_radii` clips the blurred extent at `bounds`, and
/// `shape_corner_radii` rounds the blurred silhouette at `shape_bounds`.
const SHADOW: Layout = Layout {
   size:  112,
   radii: &[(24, 8), (88, 72)],
};
const MAX_PRIMITIVES: usize = 65_536;

/// Restores every changed geometry field when `draw` returns (or unwinds),
/// so re-presenting the same `Scene` never compounds `--radius-scale`.
struct GeometryGuard {
   saved: Vec<(*mut u8, [f32; 4])>,
}

impl Drop for GeometryGuard {
   fn drop(&mut self) {
      for &(at, orig) in &self.saved {
         // SAFETY: `at` was validated as a live geometry field inside one of
         // the scene's primitive lists for the duration of `draw`.
         unsafe {
            write4(std::slice::from_raw_parts_mut(at, 16), 0, orig);
         }
      }
   }
}

/// Reads a `Vec` in `scene` as `(cap, ptr, len)` with checked address
/// arithmetic.
///
/// # Safety
///
/// `scene + at` must point to a live `Vec` (`cap`, `ptr`, `len`).
const unsafe fn vec_at(scene: usize, at: usize) -> Option<(usize, usize, usize)> {
   let Some(addr) = scene.checked_add(at) else {
      return None;
   };
   if addr == 0 || !addr.is_multiple_of(std::mem::align_of::<usize>()) {
      return None;
   }
   // SAFETY: forwarded from the caller; Rust `Vec` layout is `cap`, `ptr`,
   // `len`.
   unsafe {
      let words = addr as *const usize;
      Some((words.read(), words.add(1).read(), words.add(2).read()))
   }
}

/// Repairs split quads and scales primitive radii in the `Vec` at `scene + at`,
/// recording original geometry fields in `saved`.
///
/// # Safety
///
/// `scene + at` must be a live `Vec` of `layout` primitives not accessed
/// concurrently.
unsafe fn scale_list(
   scene: usize,
   at: usize,
   layout: &Layout,
   scale: f32,
   saved: &mut Vec<(*mut u8, [f32; 4])>,
) -> Option<()> {
   // SAFETY: forwarded from the caller.
   let (cap, ptr, len) = unsafe { vec_at(scene, at)? };
   if ptr == 0
      || len > cap
      || len > MAX_PRIMITIVES
      || !ptr.is_multiple_of(std::mem::align_of::<f32>())
   {
      return None;
   }
   let byte_len = len.checked_mul(layout.size)?;
   // Rollback uses the original allocation pointer, which outlives the
   // temporary mutable borrows used to update masks and radii.
   let base = ptr as *mut u8;
   let mut save = |offset, original| saved.push((base.wrapping_add(offset), original));
   // SAFETY: `ptr` holds `len` live primitives of `layout.size` bytes.
   let items = unsafe { std::slice::from_raw_parts_mut(base, byte_len) };
   if layout.size == QUAD_SIZE && scale > 1.0 {
      repair_quad_partitions(items, scale, &mut save);
   }
   for (index, item) in items.chunks_exact_mut(layout.size).enumerate() {
      for &(radii, bounds) in layout.radii {
         let orig = read4(item, radii);
         let scaled = scaled_radii(read4(item, bounds), orig, scale);
         if scaled.map(f32::to_bits) != orig.map(f32::to_bits) {
            save(index * layout.size + radii, orig);
            write4(item, radii, scaled);
         }
      }
   }
   Some(())
}

/// Scales corner radii in `scene`'s quads and shadows when
/// `--radius-scale` is active and not `1.0`, returning a [`GeometryGuard`]
/// that restores the original values on drop.
///
/// # Safety
///
/// `scene` must be a live `&gpui::Scene` pointer not accessed concurrently.
unsafe fn scale_scene_radii(scene: usize) -> Option<GeometryGuard> {
   let scale = crate::mana_theme::radius_scale()?;
   if !scale.is_finite() || (scale - 1.0).abs() <= 0.001 {
      return None;
   }
   let found = SCENE.get()?;
   if scene == 0 {
      return None;
   }
   let mut guard = GeometryGuard { saved: Vec::new() };
   // A panic must not unwind into the renderer.
   std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      // SAFETY: `scene` is live for the duration of `draw`, and both
      // offsets were decoded from the renderer binary.
      unsafe {
         scale_list(scene, found.quads, &QUAD, scale, &mut guard.saved);
         if let Some(shadows) = found.shadows {
            scale_list(scene, shadows, &SHADOW, scale, &mut guard.saved);
         }
      }
   }))
   .ok()?;
   (!guard.saved.is_empty()).then_some(guard)
}

/// Linux `WgpuRenderer::draw` takes six integer registers (`rdi..r9` or
/// `x0..x5`) and returns a 16-byte `Result` in `(rax, rdx)` or `(x0, x1)`.
#[cfg(all(any(x86_desktop, arm64_desktop), target_os = "linux"))]
mod abi {
   use std::sync::OnceLock;

   #[repr(C)]
   pub struct DrawRet(usize, usize);

   pub type DrawFn = unsafe extern "C" fn(usize, usize, usize, usize, usize, usize) -> DrawRet;

   static ORIG_DRAW: OnceLock<DrawFn> = OnceLock::new();

   pub fn set_orig(trampoline: usize) {
      // SAFETY: `trampoline` runs `WgpuRenderer::draw`'s displaced prologue.
      let orig = unsafe { std::mem::transmute::<usize, DrawFn>(trampoline) };
      let _ = ORIG_DRAW.set(orig);
   }

   pub unsafe extern "C" fn draw_detour(
      a0: usize,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
   ) -> DrawRet {
      let Some(orig) = ORIG_DRAW.get().copied() else {
         return DrawRet(0, 0);
      };
      // SAFETY: `a1` (`rsi` or `x1`) is `&Scene`; `_guard` restores radii and
      // `_gray` the sprites' grayscale flags on exit.
      let _guard = unsafe { super::scale_scene_radii(a1) };
      // SAFETY: as above.
      let _gray = unsafe { crate::grayscale::gray_scene(a1) };
      // SAFETY: forwarding all six register arguments to `orig`.
      unsafe { orig(a0, a1, a2, a3, a4, a5) }
   }
}

/// Windows `DirectXRenderer::draw` takes `(rcx, rdx, r8d)` and returns a
/// pointer-sized `Result` in `rax`.
#[cfg(all(target_arch = "x86_64", windows))]
mod abi {
   use std::sync::OnceLock;

   pub type DrawFn = unsafe extern "C" fn(usize, usize, usize, usize) -> usize;

   static ORIG_DRAW: OnceLock<DrawFn> = OnceLock::new();

   pub fn set_orig(trampoline: usize) {
      // SAFETY: `trampoline` runs `DirectXRenderer::draw`'s displaced prologue.
      let orig = unsafe { std::mem::transmute::<usize, DrawFn>(trampoline) };
      let _ = ORIG_DRAW.set(orig);
   }

   pub unsafe extern "C" fn draw_detour(a0: usize, a1: usize, a2: usize, a3: usize) -> usize {
      let Some(orig) = ORIG_DRAW.get().copied() else {
         return 0;
      };
      // SAFETY: `a1` (`rdx`) is `&Scene`; `_guard` restores radii and
      // `_gray` the sprites' grayscale flags on exit.
      let _guard = unsafe { super::scale_scene_radii(a1) };
      // SAFETY: as above.
      let _gray = unsafe { crate::grayscale::gray_scene(a1) };
      // SAFETY: forwarding Win64 register arguments to `orig`.
      unsafe { orig(a0, a1, a2, a3) }
   }
}

/// macOS `MetalRenderer::draw(&mut self, scene: &Scene)` takes `(x0, x1)`
/// and returns `()`.
#[cfg(all(arm64_desktop, target_os = "macos"))]
mod abi {
   use std::sync::OnceLock;

   pub type DrawFn = unsafe extern "C" fn(usize, usize);

   static ORIG_DRAW: OnceLock<DrawFn> = OnceLock::new();

   pub fn set_orig(trampoline: usize) {
      // SAFETY: `trampoline` runs `MetalRenderer::draw`'s displaced prologue.
      let orig = unsafe { std::mem::transmute::<usize, DrawFn>(trampoline) };
      let _ = ORIG_DRAW.set(orig);
   }

   pub unsafe extern "C" fn draw_detour(a0: usize, a1: usize) {
      let Some(orig) = ORIG_DRAW.get().copied() else {
         return;
      };
      // SAFETY: `a1` (`x1`) is `&Scene`; `_guard` restores radii and `_gray`
      // the sprites' grayscale flags on exit.
      let _guard = unsafe { super::scale_scene_radii(a1) };
      // SAFETY: as above.
      let _gray = unsafe { crate::grayscale::gray_scene(a1) };
      // SAFETY: forwarding `(renderer, scene)` to `orig`.
      unsafe { orig(a0, a1) };
   }
}

#[cfg(any(x86_desktop, arm64_desktop))]
pub(super) fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::SCENE_DRAW.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop themes: radius hook disabled: {err}");
         return;
      },
   };
   // Publish `SCENE` before activating the hook.
   let _ = SCENE.set(found);
   // SAFETY: runs during `prepare` before Discord's render thread exists.
   match unsafe { image.hook_entry(found.draw, abi::draw_detour as *const () as usize) } {
      Ok(trampoline) => {
         abi::set_orig(trampoline);
         // Off where the locator finds no sprite list (Linux and macOS).
         crate::grayscale::set_scene(&found);
         log::info!(
            "desktop themes: hooked renderer draw @ {:#x} for --radius-scale (quads +{:#x})",
            found.draw,
            found.quads
         );
      },
      Err(err) => log::warn!("desktop themes: hooking renderer draw: {err}"),
   }
}

#[cfg(not(any(x86_desktop, arm64_desktop)))]
pub(super) fn install(_image: &Image<'static>, _ix: &crate::located::LazyIndex<'_>) {}

#[cfg(test)]
mod tests {
   use crate::gpui_theme::{
      geometry::{
         read4,
         write4,
      },
      radius::{
         GeometryGuard,
         QUAD,
         scale_list,
      },
   };

   #[repr(align(4))]
   #[derive(Clone, Debug, PartialEq)]
   struct Quad([u8; 160]);

   const BOUNDS: [f32; 4] = [906.0, 244.0, 137.0, 32.0];

   // GPUI's fill masks for the General & Updates tab at its native 8px radius.
   const FILL: [([f32; 4], f32); 5] = [
      ([913.180_36, 245.209_69, 122.639_22, 29.580_627], 0.0),
      ([906.0, 244.0, 137.0, 1.209_686_3], 8.0),
      ([906.0, 274.790_3, 137.0, 1.209_686_3], 8.0),
      ([906.0, 245.209_69, 7.180_359, 29.580_627], 8.0),
      ([1_035.819_6, 245.209_69, 7.180_42, 29.580_627], 8.0),
   ];

   fn piece(mask: [f32; 4], radius: f32) -> Quad {
      let mut quad = Quad([0; 160]);
      quad.0[..4].copy_from_slice(&6_u32.to_le_bytes());
      write4(&mut quad.0, 8, BOUNDS);
      write4(&mut quad.0, 24, mask);
      write4(&mut quad.0, 128, [radius; 4]);
      quad
   }

   fn draw(quads: &mut [Quad], scale: f32, inspect: impl FnOnce(&[Quad])) {
      let original = quads.to_vec();
      let header = [quads.len(), quads.as_mut_ptr() as usize, quads.len()];
      let mut guard = GeometryGuard { saved: Vec::new() };
      // SAFETY: the header describes aligned 160-byte quads that stay live
      // through guard drop.
      unsafe { scale_list(header.as_ptr() as usize, 0, &QUAD, scale, &mut guard.saved) }.unwrap();
      for (quad, before) in quads.iter().zip(&original) {
         assert_eq!(quad.0[..24], before.0[..24]);
         assert_eq!(quad.0[40..128], before.0[40..128]);
         assert_eq!(quad.0[144..], before.0[144..]);
      }
      inspect(quads);
      drop(guard);
      assert_eq!(quads, original);
   }

   #[test]
   fn doubled_tab_radius_cuts_the_corner_out_of_the_fill() {
      let mut quads = FILL.map(|(mask, radius)| {
         let mut quad = piece(mask, radius);
         write4(&mut quad.0, 48, [0.0, 0.0, 1.0, 1.0]);
         quad
      });
      draw(&mut quads, 2.0, |quads| {
         let fills_pixel = |px: f32, py: f32| {
            quads.iter().any(|quad| {
               let [left, top, width, height] = read4(&quad.0, 24);
               let radius = read4(&quad.0, 128)[0];
               (left..left + width).contains(&(px + BOUNDS[0]))
                  && (top..top + height).contains(&(py + BOUNDS[1]))
                  && (radius - px).max(0.0).hypot((radius - py).max(0.0)) <= radius
            })
         };
         assert!(
            !fills_pixel(7.5, 1.5),
            "square of fill outside the themed corner"
         );
         assert!(
            fills_pixel(12.5, 1.5),
            "missing fill inside the themed corner"
         );
      });
   }
}
