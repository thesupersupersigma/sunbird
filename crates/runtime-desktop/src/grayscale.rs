//! `grayscale-media` and `grayscale-attachments`: Vencord's gray media in
//! deleted messages, on Windows. A marked row or attachment tile carries an
//! invisible fingerprint quad, and the renderer's `draw` sets the polychrome
//! sprites' `grayscale` flag inside it, except where the pointer is. GPUI
//! presents a frame only when its own scene changed, so the fingerprint's
//! alpha steps on each hover change.

use std::{
   ptr,
   sync::{
      LazyLock,
      Mutex,
      Once,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicU32,
         Ordering,
      },
      mpsc,
   },
   time::Duration,
};

use phoenix_runtime::Decoration;
use phoenix_sigs::locate::mana_theme::{
   SPRITE_BOUNDS,
   SPRITE_GRAYSCALE,
   SPRITE_OPACITY,
   SPRITE_SIZE,
   SceneDraw,
};

use crate::{
   accessories::invalidate_discord_windows,
   cache::{
      BoundedCache,
      batch,
   },
   gpui::{
      self,
      RawAnyElement,
   },
   os::{
      DesktopOs,
      Os,
   },
};

const QUAD_SIZE: usize = 160;
const MAX_PRIMITIVES: usize = 65_536;
const POSITION_ABSOLUTE: u8 = 1;
/// Where the message content column starts in a row, past the avatar
/// (stickers start exactly there on 2208).
const CONTENT_LEFT: f32 = 72.0;
/// The fingerprint's hue, saturation and lightness, and its alpha range.
const MARK: [f32; 3] = [0.7131, 0.2718, 0.3141];
const MARK_ALPHA: (f32, f32) = (0.0009, 0.0014);

/// `Scene::quads` and `Scene::polychrome_sprites`, once `draw` is hooked.
static SCENE: OnceLock<(usize, usize)> = OnceLock::new();
/// Bumped on each hover change, so the next scene differs from the last.
static STEP: AtomicU32 = AtomicU32::new(0);

/// What a message's decorators asked for.
#[derive(Clone, Default, PartialEq, Eq)]
struct Marks {
   media: bool,
   files: Vec<u64>,
}

enum Entry {
   Pending,
   Ready(Marks),
}

static CACHE: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(8192)));
static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

/// Turns the scene pass on when the locator confirmed the sprite list.
pub fn set_scene(found: &SceneDraw) {
   if let Some(poly) = found.polychrome {
      let _ = SCENE.set((found.quads, poly));
      log::info!("grayscale: polychrome sprites at scene +{poly:#x}");
   }
}

fn active() -> bool {
   SCENE.get().is_some()
      && (phoenix_runtime::wasm_decorates(Decoration::GrayscaleMedia)
         || phoenix_runtime::wasm_decorates(Decoration::GrayscaleAttachments))
}

/// Forgets what was asked for `message`, or for every message.
pub fn redecorate(message: Option<u64>) {
   if let Ok(mut cache) = CACHE.write() {
      match message {
         Some(id) => cache.remove(id),
         None => cache.clear(),
      }
   }
   invalidate_discord_windows();
}

/// What `message` is marked with, asking the plugins off this thread the
/// first time.
fn marks(message: u64) -> Option<Marks> {
   if message == 0 || !active() {
      return None;
   }
   if let Some(entry) = CACHE.read().ok()?.get(message) {
      return match entry {
         Entry::Ready(marks) if *marks != Marks::default() => Some(marks.clone()),
         _ => None,
      };
   }
   CACHE.write().ok()?.insert(message, Entry::Pending);
   let _ = worker().send(message);
   None
}

fn worker() -> &'static mpsc::Sender<u64> {
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-grayscale".to_owned())
         .spawn(move || {
            while let Ok(first) = rx.recv() {
               let mut shown = false;
               for id in batch(first, &rx) {
                  let Some(revision) = CACHE.read().ok().and_then(|cache| {
                     matches!(cache.get(id), Some(Entry::Pending))
                        .then(|| cache.revision(id))
                        .flatten()
                  }) else {
                     continue;
                  };
                  let marks = Marks {
                     media: !phoenix_runtime::wasm_decorate(Decoration::GrayscaleMedia, id)
                        .is_empty(),
                     files: phoenix_runtime::wasm_decorate(Decoration::GrayscaleAttachments, id)
                        .iter()
                        .flat_map(|rendered| &rendered.pieces)
                        .filter_map(|piece| piece.text.trim().parse().ok())
                        .collect(),
                  };
                  let any = marks != Marks::default();
                  shown |= any
                     && CACHE.write().is_ok_and(|mut cache| {
                        cache
                           .replace_at(id, revision, Entry::Ready(marks))
                           .is_some()
                     });
               }
               if shown {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

/// Whether the attachment at `url` on `message` should draw gray.
pub fn attachment(message: u64, url: &[u8]) -> bool {
   attachment_id(url)
      .is_some_and(|id| marks(message).is_some_and(|marks| marks.files.contains(&id)))
}

/// The id in a cdn or media proxy attachment URL,
/// `.../attachments/<channel>/<id>/<name>`.
fn attachment_id(url: &[u8]) -> Option<u64> {
   const AT: &[u8] = b"/attachments/";
   let start = url.windows(AT.len()).position(|w| w == AT)? + AT.len();
   let mut parts = url[start..].split(|&b| b == b'/');
   parts.next()?;
   std::str::from_utf8(parts.next()?).ok()?.parse().ok()
}

/// Wraps the row `sret` holds with a fingerprint over its content column
/// when `message`'s media should draw gray.
pub fn wrap_row(sret: *mut RawAnyElement, message: u64) {
   if !marks(message).is_some_and(|marks| marks.media) || !gpui::supports_push_any() {
      return;
   }
   let (Some(mut wrapper), Some(mut mark)) = (gpui::v_stack(0.0), mark_layer(CONTENT_LEFT)) else {
      return;
   };
   // SAFETY: `sret` holds the rendered row, and gets it back or the wrapper.
   let mut row = unsafe { ptr::read(sret) };
   if !gpui::push_any(&mut wrapper, &mut row) {
      // SAFETY: the row was not moved into the wrapper.
      unsafe { ptr::write(sret, row) };
      return;
   }
   gpui::push_any(&mut wrapper, &mut mark);
   gpui::write_any(wrapper, sret);
}

/// An absolutely placed fingerprint filling its parent from `left` pixels in.
pub fn mark_layer(left: f32) -> Option<RawAnyElement> {
   let mut layer = gpui::raw_div()?;
   let step = u16::try_from(STEP.load(Ordering::Relaxed) % 16).map_or(0.0, f32::from);
   let alpha = 0.00002f32.mul_add(step, 0.001);
   gpui::style_div(&mut layer, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui::gpui_px(0.0));
      s.length(s.at.inset[3], gpui::gpui_px(left));
      s.solid_background([MARK[0], MARK[1], MARK[2], alpha]);
   });
   gpui::div_any(layer)
}

fn read4(buf: &[u8], at: usize) -> [f32; 4] {
   std::array::from_fn(|i| read_f32(buf, at + 4 * i))
}

fn read_f32(buf: &[u8], at: usize) -> f32 {
   f32::from_bits(read_u32(buf, at))
}

fn read_u32(buf: &[u8], at: usize) -> u32 {
   buf.get(at..at + 4)
      .and_then(|bytes| bytes.try_into().ok())
      .map_or(u32::MAX, u32::from_le_bytes)
}

/// A solid fingerprint quad's bounds.
fn mark_of(quad: &[u8]) -> Option<[f32; 4]> {
   let [h, s, l, a] = read4(quad, 48);
   let near = |value: f32, want: f32| (value - want).abs() <= 5.0e-4;
   (read_u32(quad, 40) == 0
      && near(h, MARK[0])
      && near(s, MARK[1])
      && near(l, MARK[2])
      && (MARK_ALPHA.0..=MARK_ALPHA.1).contains(&a))
   .then(|| read4(quad, 8))
   .filter(|bounds| bounds.iter().all(|v| v.is_finite()))
}

fn contains([x, y, w, h]: [f32; 4], [px, py]: [f32; 2]) -> bool {
   (x..x + w).contains(&px) && (y..y + h).contains(&py)
}

/// What one draw grays: the flags' offsets in the sprite list, the bounds
/// of every sprite inside a fingerprint, and the one the pointer reveals.
#[derive(Debug, Default, PartialEq)]
struct Plan {
   gray:     Vec<usize>,
   shown:    Vec<[f32; 4]>,
   revealed: Option<[f32; 4]>,
}

/// Plans the flags for `sprites` inside `marks`, or `None` when any sprite
/// reads as something other than GPUI's `PolychromeSprite`.
fn plan(sprites: &[u8], marks: &[[f32; 4]], cursor: Option<[f32; 2]>) -> Option<Plan> {
   let mut plan = Plan::default();
   let mut hits = Vec::new();
   for (index, sprite) in sprites.as_chunks::<SPRITE_SIZE>().0.iter().enumerate() {
      let flag = read_u32(sprite, SPRITE_GRAYSCALE);
      let bounds = read4(sprite, SPRITE_BOUNDS);
      if flag > 1
         || !(0.0..=1.0).contains(&read_f32(sprite, SPRITE_OPACITY))
         || !bounds.iter().all(|v| v.is_finite())
         || bounds[2] < 0.0
         || bounds[3] < 0.0
      {
         return None;
      }
      let center = [bounds[0] + bounds[2] / 2.0, bounds[1] + bounds[3] / 2.0];
      if flag == 1 || !marks.iter().any(|&mark| contains(mark, center)) {
         continue;
      }
      plan.shown.push(bounds);
      if cursor.is_some_and(|cursor| contains(bounds, cursor)) {
         plan.revealed.get_or_insert(bounds);
      } else {
         hits.push(index * SPRITE_SIZE + SPRITE_GRAYSCALE);
      }
   }
   plan.gray = hits;
   Some(plan)
}

/// The sprites one window drew gray, for the hover poller.
struct Drawn {
   shown:    Vec<[f32; 4]>,
   revealed: Option<[u32; 4]>,
}

static DRAWN: Mutex<Drawn> = Mutex::new(Drawn {
   shown:    Vec::new(),
   revealed: None,
});

fn bits(bounds: [f32; 4]) -> [u32; 4] {
   bounds.map(f32::to_bits)
}

fn publish(shown: Vec<[f32; 4]>, revealed: Option<[f32; 4]>) {
   let mut drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
   drawn.shown = shown;
   drawn.revealed = revealed.map(bits);
}

/// Redraws when the pointer moves onto or off a gray sprite. Polling, since
/// the scene pass runs only when GPUI draws.
fn ensure_poller() {
   static STARTED: Once = Once::new();
   STARTED.call_once(|| {
      let _ = std::thread::Builder::new()
         .name("sunbird-grayscale-hover".to_owned())
         .spawn(|| {
            let mut asked = None;
            loop {
               std::thread::sleep(Duration::from_millis(30));
               let (now, revealed) = {
                  let drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
                  if drawn.shown.is_empty() {
                     continue;
                  }
                  let now = Os::cursor()
                     .and_then(|cursor| drawn.shown.iter().copied().find(|&b| contains(b, cursor)));
                  (now.map(bits), drawn.revealed)
               };
               if now != revealed && Some(now) != asked {
                  asked = Some(now);
                  STEP.fetch_add(1, Ordering::Relaxed);
                  invalidate_discord_windows();
               } else if now == revealed {
                  asked = None;
               }
            }
         });
   });
}

/// Clears the flags [`gray_scene`] set when `draw` returns, so a scene drawn
/// again never keeps a stale one.
pub struct Grayed(Vec<*mut u8>);

impl Drop for Grayed {
   fn drop(&mut self) {
      for &flag in &self.0 {
         // SAFETY: each flag was a live sprite's `grayscale` field for this
         // `draw`, which has not returned to GPUI yet.
         unsafe { flag.cast::<[u8; 4]>().write([0; 4]) };
      }
   }
}

/// The `Vec` of `size`-byte items at `scene + at`, checked.
///
/// # Safety
///
/// `scene + at` is a live `Vec` (`cap`, `ptr`, `len`) nothing else touches
/// while the slice lives.
unsafe fn items<'a>(scene: usize, at: usize, size: usize) -> Option<&'a mut [u8]> {
   let addr = scene.checked_add(at)?;
   if addr == 0 || !addr.is_multiple_of(align_of::<usize>()) {
      return None;
   }
   // SAFETY: forwarded from the caller; Rust's `Vec` is `cap`, `ptr`, `len`.
   let (cap, ptr, len) = unsafe {
      let words = addr as *const usize;
      (words.read(), words.add(1).read(), words.add(2).read())
   };
   if ptr == 0 || len > cap || len > MAX_PRIMITIVES || !ptr.is_multiple_of(align_of::<f32>()) {
      return None;
   }
   // SAFETY: the Vec holds `len` initialized items of `size` bytes.
   Some(unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, len.checked_mul(size)?) })
}

/// Grays the sprites inside this scene's fingerprints for one `draw`.
///
/// # Safety
///
/// `scene` is the live `&gpui::Scene` `draw` received, not touched
/// concurrently.
pub unsafe fn gray_scene(scene: usize) -> Option<Grayed> {
   let &(quads_at, poly_at) = SCENE.get()?;
   if scene == 0 || !active() {
      return None;
   }
   // A panic must not unwind into the renderer.
   std::panic::catch_unwind(|| {
      // SAFETY: forwarded from the caller, offsets from the locator.
      let quads = unsafe { items(scene, quads_at, QUAD_SIZE)? };
      let marks = quads
         .as_chunks::<QUAD_SIZE>()
         .0
         .iter()
         .filter_map(|quad| mark_of(quad))
         .collect::<Vec<_>>();
      if marks.is_empty() {
         publish(Vec::new(), None);
         return None;
      }
      // SAFETY: as above.
      let sprites = unsafe { items(scene, poly_at, SPRITE_SIZE)? };
      let plan = plan(sprites, &marks, Os::cursor())?;
      let base = sprites.as_mut_ptr();
      let flags = plan
         .gray
         .iter()
         .map(|&at| {
            let flag = base.wrapping_add(at);
            // SAFETY: `at` is a sprite's `grayscale` field inside `sprites`.
            unsafe { flag.cast::<[u8; 4]>().write(1u32.to_le_bytes()) };
            flag
         })
         .collect();
      publish(plan.shown, plan.revealed);
      ensure_poller();
      Some(Grayed(flags))
   })
   .ok()
   .flatten()
}

#[cfg(test)]
mod tests {
   use super::*;

   fn sprite(bounds: [f32; 4]) -> Vec<u8> {
      let mut out = vec![0u8; SPRITE_SIZE];
      out[SPRITE_OPACITY..SPRITE_OPACITY + 4].copy_from_slice(&1.0f32.to_le_bytes());
      for (i, v) in bounds.iter().enumerate() {
         let at = SPRITE_BOUNDS + 4 * i;
         out[at..at + 4].copy_from_slice(&v.to_le_bytes());
      }
      out
   }

   #[test]
   fn attachment_ids_come_from_cdn_and_proxy_urls() {
      assert_eq!(
         attachment_id(b"https://cdn.discordapp.com/attachments/12/34/a.png?ex=1"),
         Some(34)
      );
      assert_eq!(
         attachment_id(b"https://media.discordapp.net/attachments/12/34/a.png"),
         Some(34)
      );
      assert_eq!(
         attachment_id(b"https://images-ext-1.discordapp.net/external/x/a.png"),
         None
      );
      assert_eq!(
         attachment_id(b"https://cdn.discordapp.com/attachments/12/x/a.png"),
         None
      );
   }

   #[test]
   fn fingerprint_quads_match_only_the_mark() {
      let mut quad = vec![0u8; QUAD_SIZE];
      let put = |quad: &mut [u8], at: usize, v: [f32; 4]| {
         for (i, x) in v.iter().enumerate() {
            quad[at + 4 * i..at + 4 * i + 4].copy_from_slice(&x.to_le_bytes());
         }
      };
      put(&mut quad, 8, [375.0, 252.0, 1264.0, 48.0]);
      put(&mut quad, 48, [0.7131, 0.2718, 0.3141, 0.0013]);
      assert_eq!(mark_of(&quad), Some([375.0, 252.0, 1264.0, 48.0]));
      put(&mut quad, 48, [0.7131, 0.2718, 0.3141, 0.12]);
      assert_eq!(mark_of(&quad), None);
      put(&mut quad, 48, [0.5, 0.2718, 0.3141, 0.001]);
      assert_eq!(mark_of(&quad), None);
   }

   #[test]
   fn plan_grays_inside_marks_and_reveals_under_the_pointer() {
      let mark = [447.0, 100.0, 800.0, 300.0];
      let avatar = sprite([391.0, 100.0, 40.0, 40.0]);
      let emoji = sprite([500.0, 110.0, 22.0, 22.0]);
      let tile = sprite([447.0, 140.0, 240.0, 160.0]);
      let sprites = [avatar, emoji, tile].concat();
      let plan = plan(&sprites, &[mark], Some([510.0, 120.0])).unwrap();
      assert_eq!(plan.gray, vec![2 * SPRITE_SIZE + SPRITE_GRAYSCALE]);
      assert_eq!(plan.shown.len(), 2);
      assert_eq!(plan.revealed, Some([500.0, 110.0, 22.0, 22.0]));
   }

   #[test]
   fn plan_refuses_anything_but_sprites() {
      let mut bad = sprite([0.0, 0.0, 10.0, 10.0]);
      bad[SPRITE_GRAYSCALE] = 7;
      assert_eq!(plan(&bad, &[[0.0, 0.0, 50.0, 50.0]], None), None);
      let mut nan = sprite([0.0, 0.0, 10.0, 10.0]);
      nan[SPRITE_OPACITY..SPRITE_OPACITY + 4].copy_from_slice(&f32::NAN.to_le_bytes());
      assert_eq!(plan(&nan, &[[0.0, 0.0, 50.0, 50.0]], None), None);
   }
}
