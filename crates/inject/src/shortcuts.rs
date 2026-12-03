//! The Start Menu and Desktop shortcuts, through the shell's `IShellLinkW`.
//! A hidden PowerShell child is one of the dropper patterns Defender flags.
//!
//! The shortcuts carry [`APP_ID`], which the runtime also gives Discord's
//! window, so a pinned Sunbird and the Discord it starts share one taskbar
//! button.

use std::{
   ffi::{
      OsStr,
      OsString,
      c_void,
   },
   fs,
   os::windows::ffi::{
      OsStrExt as _,
      OsStringExt as _,
   },
   path::{
      Path,
      PathBuf,
   },
   ptr,
   slice,
};

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

impl Guid {
   #[expect(
      clippy::cast_possible_truncation,
      reason = "splits the u128 into its fields"
   )]
   const fn new(value: u128) -> Self {
      Self(
         (value >> 96) as u32,
         (value >> 80) as u16,
         (value >> 64) as u16,
         (value as u64).to_be_bytes(),
      )
   }
}

const FOLDER_PROGRAMS: Guid = Guid::new(0xA77F_5D77_2E2B_44C3_A6A2_ABA6_0105_4A51);
const FOLDER_DESKTOP: Guid = Guid::new(0xB4BF_CC3A_DB2C_424C_B029_7FE9_9A87_C641);
const SHELL_LINK: Guid = Guid::new(0x0002_1401_0000_0000_C000_0000_0000_0046);
const ISHELL_LINK_W: Guid = Guid::new(0x0002_14F9_0000_0000_C000_0000_0000_0046);
const IPERSIST_FILE: Guid = Guid::new(0x0000_010B_0000_0000_C000_0000_0000_0046);
const IPROPERTY_STORE: Guid = Guid::new(0x886D_8EEB_8CF2_4446_8D02_CDBA_1DBD_CF99);
const FOLDER_QUICK_LAUNCH: Guid = Guid::new(0x52A4_F021_7B75_48A9_9F6B_4B87_A210_BC8F);

/// Sunbird's `AppUserModelID`, which `phoenix-ui-desktop` also gives Discord's
/// window.
pub const APP_ID: &str = "tools.sunbird.Sunbird";
const APP_USER_MODEL_ID: PropertyKey = PropertyKey {
   fmtid: Guid::new(0x9F4C_2855_9F79_4B39_A8D0_E1D4_2DE1_D5F3),
   pid:   5,
};
const STGM_READWRITE: u32 = 2;
const VT_LPWSTR: u16 = 31;

const APARTMENT_THREADED: u32 = 2;
const INPROC_SERVER: u32 = 1;

type SetText = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;

/// `IShellLinkW`'s vtable, with the slots it does not call left as padding.
#[repr(C)]
struct ShellLink {
   query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
   _add_ref:        usize,
   release:         unsafe extern "system" fn(*mut c_void) -> u32,
   _ids:            [usize; 4],
   set_description: SetText,
   _working_dir:    [usize; 3],
   set_arguments:   SetText,
   _hotkey_show:    [usize; 5],
   set_icon:        unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
   _relative:       [usize; 2],
   set_path:        SetText,
}

/// `IPersistFile`'s vtable up to `Save`.
#[repr(C)]
struct PersistFile {
   _unknown: [usize; 5],
   load:     unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32,
   save:     unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
}

#[repr(C)]
struct PropertyKey {
   fmtid: Guid,
   pid:   u32,
}

/// A `PROPVARIANT`, read and written here only as a `VT_LPWSTR`.
#[repr(C)]
struct PropVariant {
   vt:        u16,
   _reserved: [u16; 3],
   text:      *mut u16,
   _rest:     usize,
}

/// `IPropertyStore`'s vtable up to `Commit`.
#[repr(C)]
struct PropertyStore {
   _unknown:  [usize; 5],
   get_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32,
   set_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *const PropVariant) -> i32,
   commit:    unsafe extern "system" fn(*mut c_void) -> i32,
}

#[link(name = "ole32")]
unsafe extern "system" {
   fn CoInitializeEx(reserved: *mut c_void, model: u32) -> i32;
   fn CoCreateInstance(
      class: *const Guid,
      outer: *mut c_void,
      context: u32,
      interface: *const Guid,
      out: *mut *mut c_void,
   ) -> i32;
   fn CoTaskMemFree(ptr: *mut c_void);
   fn PropVariantClear(value: *mut PropVariant) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
   fn SHGetKnownFolderPath(
      folder: *const Guid,
      flags: u32,
      token: *mut c_void,
      path: *mut *mut u16,
   ) -> i32;
   fn SetCurrentProcessExplicitAppUserModelID(id: *const u16) -> i32;
}

/// Groups the launcher's own message boxes under [`APP_ID`], also when a
/// restart or autostart starts it rather than a shortcut.
pub fn set_process_app_id() {
   let id = wide(APP_ID);
   // SAFETY: a NUL-terminated string, set before the launcher shows a window.
   unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()) };
}

fn init_com() -> misstep::Result<()> {
   // SAFETY: the launcher's only thread, which never initializes COM another
   // way. It stays initialized until the process exits.
   check(
      unsafe { CoInitializeEx(ptr::null_mut(), APARTMENT_THREADED) },
      "CoInitializeEx",
   )
}

/// A COM object, released on drop. Every interface's vtable starts with
/// `IUnknown`, so `release` is always the third slot.
struct Com(*mut c_void);

impl Com {
   fn vtable<T>(&self) -> &T {
      // SAFETY: a COM object starts with a pointer to its vtable.
      unsafe { &**self.0.cast::<*const T>() }
   }
}

impl Drop for Com {
   fn drop(&mut self) {
      // SAFETY: the object is live and this guard holds its reference.
      unsafe { (self.vtable::<ShellLink>().release)(self.0) };
   }
}

fn check(result: i32, call: &str) -> misstep::Result<()> {
   if result < 0 {
      misstep::bail!("{call} failed ({result:#x})");
   }
   Ok(())
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
   text.as_ref().encode_wide().chain([0]).collect()
}

/// A known folder's path, which follows a OneDrive-redirected desktop.
fn known_folder(id: &Guid) -> misstep::Result<PathBuf> {
   let mut raw = ptr::null_mut::<u16>();
   // SAFETY: `raw` receives a CoTaskMem string, freed below.
   check(
      unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &raw mut raw) },
      "SHGetKnownFolderPath",
   )?;
   // SAFETY: the call succeeded, so `raw` is a NUL-terminated string.
   let path = unsafe {
      let mut len = 0;
      while *raw.add(len) != 0 {
         len += 1;
      }
      OsString::from_wide(slice::from_raw_parts(raw, len))
   };
   // SAFETY: allocated by `SHGetKnownFolderPath`.
   unsafe { CoTaskMemFree(raw.cast()) };
   Ok(path.into())
}

fn create(
   shortcut: &Path,
   target: &Path,
   args: &str,
   description: &str,
   icon: &Path,
) -> misstep::Result<()> {
   let mut raw = ptr::null_mut();
   // SAFETY: COM is initialized on this thread.
   check(
      unsafe {
         CoCreateInstance(
            &SHELL_LINK,
            ptr::null_mut(),
            INPROC_SERVER,
            &ISHELL_LINK_W,
            &raw mut raw,
         )
      },
      "CoCreateInstance",
   )?;
   let link = Com(raw);
   let shell = link.vtable::<ShellLink>();
   let (target, args, description, icon) =
      (wide(target), wide(args), wide(description), wide(icon));
   // SAFETY: a live `IShellLinkW` and NUL-terminated strings.
   unsafe {
      check((shell.set_path)(link.0, target.as_ptr()), "SetPath")?;
      check((shell.set_arguments)(link.0, args.as_ptr()), "SetArguments")?;
      check(
         (shell.set_description)(link.0, description.as_ptr()),
         "SetDescription",
      )?;
      check(
         (shell.set_icon)(link.0, icon.as_ptr(), 0),
         "SetIconLocation",
      )?;
   }
   let mut raw = ptr::null_mut();
   // SAFETY: a live `IShellLinkW`.
   check(
      unsafe { (shell.query_interface)(link.0, &IPERSIST_FILE, &raw mut raw) },
      "QueryInterface",
   )?;
   let file = Com(raw);
   let shortcut = wide(shortcut);
   // SAFETY: a live `IPersistFile` and a NUL-terminated path.
   check(
      unsafe { (file.vtable::<PersistFile>().save)(file.0, shortcut.as_ptr(), 1) },
      "Save",
   )
}

/// The Start Menu and Desktop shortcuts, and a Start Menu one for access gate
/// only, for when the runtime crashes on a Discord build it doesn't know yet.
/// Adds them when missing, or removes them.
pub fn sync(local: &Path, launcher: &Path, remove: bool) -> misstep::Result<()> {
   let programs = known_folder(&FOLDER_PROGRAMS)?;
   let desktop = known_folder(&FOLDER_DESKTOP)?;
   let links = [
      (programs.join("Sunbird.lnk"), "", "Discord with Sunbird"),
      (desktop.join("Sunbird.lnk"), "", "Discord with Sunbird"),
      (
         programs.join("Sunbird (access gate only).lnk"),
         "--no-runtime",
         "Discord past the access gate, without plugins",
      ),
   ];
   if remove {
      for (lnk, ..) in &links {
         let _ = fs::remove_file(lnk);
      }
      return Ok(());
   }
   init_com()?;
   let icon = local.join(r"DiscordPhoenix\app\Discord.exe");
   for (lnk, args, description) in &links {
      if !lnk.exists() {
         create(lnk, launcher, args, description, &icon)?;
      }
   }
   Ok(())
}

/// Gives an existing shortcut [`APP_ID`], leaving the file untouched when it
/// already has it.
fn stamp(lnk: &Path) -> misstep::Result<()> {
   let mut raw = ptr::null_mut();
   // SAFETY: COM is initialized on this thread.
   check(
      unsafe {
         CoCreateInstance(
            &SHELL_LINK,
            ptr::null_mut(),
            INPROC_SERVER,
            &IPERSIST_FILE,
            &raw mut raw,
         )
      },
      "CoCreateInstance",
   )?;
   let file = Com(raw);
   let persist = file.vtable::<PersistFile>();
   let path = wide(lnk);
   // SAFETY: a live `IPersistFile` and a NUL-terminated path.
   check(
      unsafe { (persist.load)(file.0, path.as_ptr(), STGM_READWRITE) },
      "Load",
   )?;
   let mut raw = ptr::null_mut();
   // SAFETY: a live `IPersistFile`, whose vtable opens with `IUnknown`'s.
   check(
      unsafe {
         (file.vtable::<ShellLink>().query_interface)(file.0, &IPROPERTY_STORE, &raw mut raw)
      },
      "QueryInterface",
   )?;
   let store = Com(raw);
   let props = store.vtable::<PropertyStore>();
   let id = wide(APP_ID);
   let mut value = PropVariant {
      vt:        0,
      _reserved: [0; 3],
      text:      ptr::null_mut(),
      _rest:     0,
   };
   // SAFETY: a live `IPropertyStore`. A `VT_LPWSTR` is a NUL-terminated
   // string, so the slice stops at its terminator or at the first unit that
   // differs, and `value` is cleared once read.
   let current = unsafe {
      let same = (props.get_value)(store.0, &APP_USER_MODEL_ID, &raw mut value) >= 0
         && value.vt == VT_LPWSTR
         && !value.text.is_null()
         && id
            .iter()
            .enumerate()
            .all(|(at, &unit)| *value.text.add(at) == unit);
      PropVariantClear(&raw mut value);
      same
   };
   if current {
      return Ok(());
   }
   let value = PropVariant {
      vt:        VT_LPWSTR,
      _reserved: [0; 3],
      text:      id.as_ptr().cast_mut(),
      _rest:     0,
   };
   // SAFETY: a live `IPropertyStore` and `IPersistFile` on the loaded link,
   // and `SetValue` copies `value`'s string.
   unsafe {
      check(
         (props.set_value)(store.0, &APP_USER_MODEL_ID, &raw const value),
         "SetValue",
      )?;
      check((props.commit)(store.0), "Commit")?;
      check((persist.save)(file.0, ptr::null(), 1), "Save")
   }
}

/// Gives each Sunbird shortcut that exists [`APP_ID`], the copy Windows keeps
/// for a taskbar pin included, so shortcuts older launchers made group with
/// Discord's window too. The access-gate-only one keeps none: without the
/// runtime, Discord's window keeps Discord's own id.
pub fn stamp_all() -> misstep::Result<()> {
   init_com()?;
   let links = [
      known_folder(&FOLDER_PROGRAMS)?.join("Sunbird.lnk"),
      known_folder(&FOLDER_DESKTOP)?.join("Sunbird.lnk"),
      known_folder(&FOLDER_QUICK_LAUNCH)?.join(r"User Pinned\TaskBar\Sunbird.lnk"),
   ];
   // A link that can't take it, say a read-only one, leaves the others to.
   for lnk in links.iter().filter(|lnk| lnk.is_file()) {
      let _ = stamp(lnk);
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   #[test]
   fn stamps_a_shortcut_with_the_app_id() {
      super::init_com().unwrap();
      let dir = std::env::temp_dir().join(format!("sunbird-stamp-{}", std::process::id()));
      std::fs::create_dir_all(&dir).unwrap();
      let lnk = dir.join("Sunbird.lnk");
      let exe = std::env::current_exe().unwrap();
      super::create(&lnk, &exe, "", "test", &exe).unwrap();
      super::stamp(&lnk).unwrap();
      // The second pass finds the id already there.
      super::stamp(&lnk).unwrap();
      let bytes = std::fs::read(&lnk).unwrap();
      let _ = std::fs::remove_dir_all(&dir);
      let id: Vec<u8> = super::APP_ID
         .encode_utf16()
         .flat_map(u16::to_le_bytes)
         .collect();
      assert!(bytes.windows(id.len()).any(|window| window == id));
   }

   #[test]
   fn shares_the_app_id_with_discords_window() {
      let window_side = include_str!("../../ui-desktop/src/windows.rs");
      assert!(window_side.contains(&format!("\"{}\"", super::APP_ID)));
   }
}
