mod markdown;

use std::{
   cell::RefCell,
   collections::{
      BTreeSet,
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord::{
      Endpoint,
      Method,
      Pattern,
      Request as DiscordRequest,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::{
      Body,
      Message,
      MessageFlags,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      defer,
      now,
      running_on,
      sleep,
      utc_offset,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   rewrite::{
      enqueue,
      intercept,
      set_raw_json,
   },
   settings::{
      Choice as SelectChoice,
      Kind,
      Select,
      Spec,
      SwitchSpec,
   },
   storage,
   stores::{
      Cell,
      sql,
   },
   types::{
      Icon,
      Platform,
      Snowflake,
   },
   ui::{
      Action,
      Align,
      Chat,
      ChatKind,
      Choice,
      Component,
      Decorator,
      MessageAction,
      Mounted,
      Node,
      Piece,
      PieceStyle,
      Rendered,
      Space,
      Stack,
      StyledPiece,
      StyledRendered,
      Text,
      TextStyle,
      add_chat_action,
      add_edited_click,
      add_hover_action,
      add_message_action,
      decorate,
      hide_hover_buttons,
      hide_message_items,
      open_page,
      skip_edit_last,
      toast,
   },
};
use sunbird_sdk::{
   Api,
   Decoration,
   Event,
   MessageItem,
};

/// Vencord's `deleteStyle`.
#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Choice)]
enum DeleteStyle {
   #[choice(value = "text", label = "Red text")]
   Text,
   #[choice(value = "overlay", label = "Red overlay")]
   Overlay,
}

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "keepDeleted",
      title = "Keep deleted messages",
      description = "Keep deleted messages, in red",
      default = true
   )]
   keep_deleted:         bool,
   #[setting(
      key = "deleteStyle",
      title = "Deleted message style",
      description = "How deleted messages are marked. Phones draw no overlay and use red text",
      default = DeleteStyle::Text
   )]
   delete_style:         DeleteStyle,
   #[setting(
      key = "collapseDeleted",
      title = "Collapse deleted messages",
      description = "Fold runs of deleted messages into one row that opens on click, like blocked \
                     messages. Desktop only",
      default = false
   )]
   collapse_deleted:     bool,
   #[setting(
      key = "logEdits",
      title = "Log edits",
      description = "Record earlier versions of edited messages",
      default = true
   )]
   log_edits:            bool,
   #[setting(
      key = "keepEdits",
      title = "Show edits inline",
      description = "Show earlier versions under edited messages",
      default = true
   )]
   keep_edits:           bool,
   #[setting(
      key = "keepAttachments",
      title = "Keep removed attachments",
      description = "Leave attachments an edit took off the message in place",
      default = true
   )]
   keep_attachments:     bool,
   #[setting(
      key = "ignoreBots",
      title = "Ignore bots",
      description = "Skip messages sent by bots",
      default = true
   )]
   ignore_bots:          bool,
   #[setting(
      key = "ignoreSelf",
      title = "Ignore yourself",
      description = "Skip your own messages",
      default = false
   )]
   ignore_self:          bool,
   #[setting(
      key = "ignoreUsers",
      title = "Ignored users",
      description = "User IDs separated by commas or spaces",
      default = ""
   )]
   ignore_users:         String,
   #[setting(
      key = "ignoreChannels",
      title = "Ignored channels",
      description = "Channel IDs separated by commas or spaces. A category or forum also covers \
                     the channels and threads directly under it",
      default = ""
   )]
   ignore_channels:      String,
   #[setting(
      key = "ignoreGuilds",
      title = "Ignored servers",
      description = "Server IDs separated by commas or spaces",
      default = ""
   )]
   ignore_guilds:        String,
   #[setting(
      key = "keepAcrossRestarts",
      title = "Keep history across restarts",
      description = "Save deleted messages and edit history on this device. Turning it off erases \
                     what was saved",
      default = false
   )]
   keep_across_restarts: bool,
   #[setting(
      key = "daysToKeep",
      title = "Days to keep saved history",
      description = "0 keeps it until newer history pushes it out",
      default = 30.0
   )]
   days_to_keep:         f64,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   History,
   Deleted,
   Create,
   Update,
   Delete,
   Bulk,
   Ready,
   MessagesGet,
   DeleteConfirm,
   Restore,
   Clear,
   Highlight,
   Parent,
   Items,
   HoverClear,
   HoverOnly,
   ClearChat,
   Dm,
   SkipEdit,
   Edited,
   HistoryPage,
   GrayMedia,
   GrayFiles,
   Collapse,
}

const RED: u32 = 0xFFF23F43;
/// Vencord's overlay, `--red-430` at 15%.
const OVERLAY: u32 = 0x26F0_4747;
/// `--red-460`, Vencord's link and embed title color on deleted messages.
const RED_LINK: u32 = 0xFFBE_3535;
/// `--text-link` on dark themes.
const LINK: u32 = 0xFF00_A8FC;
/// Behind inline code and spoilers in the history, readable on either theme.
const CODE_BG: u32 = 0x2E80_8080;
const SPOILER_BG: u32 = 0x4D80_8080;
const LIMIT: usize = 8192;
const CHANGES_LIMIT: usize = 50;
const RESTORE_DELAY_MS: u32 = 300;
const SAVED: &str = "history:";
const SAVED_LIMIT: usize = 512;
const SAVED_CHARS: usize = 1_000_000;
const DAY: u64 = 86_400_000;
/// Message ids kept per channel and channels kept, to find runs of deleted
/// messages.
const ORDER_LIMIT: usize = 2048;
const ORDER_CHANNELS: usize = 32;

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct AttachmentData {
   id:       u64,
   filename: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Change {
   text:    String,
   removed: bool,
   at:      u64,
}

#[derive(Clone, Debug, Default, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Entry {
   #[json(default)]
   content:     String,
   #[json(default)]
   attachments: Vec<AttachmentData>,
   #[json(default)]
   changes:     Vec<Change>,
   deleted_at:  Option<u64>,
   channel:     Option<u64>,
   guild:       Option<u64>,
   author:      Option<u64>,
   message:     Option<String>,
   #[json(default)]
   repainted:   bool,
   /// Attachments an edit took off that the plugin put back.
   #[json(default)]
   readded:     Vec<u64>,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SavedRow {
   id:          u64,
   content:     String,
   attachments: Vec<AttachmentData>,
   changes:     Vec<Change>,
   deleted_at:  Option<u64>,
   channel:     Option<u64>,
   guild:       Option<u64>,
   author:      Option<u64>,
   message:     Option<String>,
   #[json(default)]
   readded:     Vec<u64>,
}

#[derive(sunbird_sdk::ToJson)]
struct DeleteEvent {
   id:         String,
   channel_id: String,
   #[json(skip_if_none)]
   guild_id:   Option<String>,
}

#[derive(sunbird_sdk::ToJson)]
struct Repainted {
   id:         u64,
   channel_id: Option<u64>,
   #[json(skip_if_none)]
   guild_id:   Option<u64>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::new());
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static INTERCEPTORS: RefCell<Vec<sunbird::plugin::discord::Interceptor>> = const { RefCell::new(Vec::new()) };
   static HISTORY: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   static DELETED: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   /// Gray media in deleted messages and on removed attachments, where the
   /// host draws them (none on older hosts).
   static GRAY: RefCell<Vec<Decorator>> = const { RefCell::new(Vec::new()) };
   static COLLAPSE: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
   static HIDING: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static HOVER_ONLY: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static GATES: RefCell<Vec<Mounted>> = const { RefCell::new(Vec::new()) };
   static PAGE: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static PARENTS: RefCell<HashMap<u64, Parent>> = RefCell::new(HashMap::new());
   static CHAT_ACTION: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   /// Each user's DM channel as Phoenix's cache has it, for their menu.
   static DMS: RefCell<HashMap<u64, Dm>> = RefCell::new(HashMap::new());
}

#[derive(Clone, Copy)]
enum Dm {
   Looking,
   Channel(u64),
}

/// A channel's parent as Phoenix's cache has it, for ignoring a category's
/// channels.
#[derive(Clone, Copy)]
enum Parent {
   Looking,
   Top,
   Under(u64),
}

struct State {
   seen:    HashMap<u64, Entry>,
   account: Option<u64>,
   /// Messages an ignore setting skipped, so their delete isn't kept either.
   skipped: HashSet<u64>,
   /// Deleted messages whose highlight was toggled off, until restart as in
   /// Vencord.
   plain:   HashSet<u64>,
   /// Every message id seen per channel, logged or not, so a run of deleted
   /// messages ends at the first one still there.
   order:   HashMap<u64, BTreeSet<u64>>,
}

impl State {
   fn slot(&mut self, id: u64) -> &mut Entry {
      if !self.seen.contains_key(&id)
         && self.seen.len() >= LIMIT
         && let Some(oldest) = self.seen.keys().next().copied()
      {
         self.seen.remove(&oldest);
      }
      self.seen.entry(id).or_default()
   }

   fn skip(&mut self, id: u64) {
      if self.skipped.len() >= LIMIT {
         self.skipped.clear();
      }
      self.skipped.insert(id);
   }

   fn new() -> State {
      State {
         seen:    HashMap::new(),
         account: None,
         skipped: HashSet::new(),
         plain:   HashSet::new(),
         order:   HashMap::new(),
      }
   }

   fn note(&mut self, channel: u64, id: u64) {
      if !self.order.contains_key(&channel)
         && self.order.len() >= ORDER_CHANNELS
         && let Some(stale) = self
            .order
            .iter()
            .min_by_key(|(_, ids)| ids.last().copied())
            .map(|(channel, _)| *channel)
      {
         self.order.remove(&stale);
      }
      let ids = self.order.entry(channel).or_default();
      ids.insert(id);
      while ids.len() > ORDER_LIMIT {
         ids.pop_first();
      }
   }

   fn is_deleted(&self, id: u64) -> bool {
      self
         .seen
         .get(&id)
         .is_some_and(|entry| entry.deleted_at.is_some())
   }

   /// The run of deleted messages `id` is in: its first message and length.
   fn run(&self, id: u64) -> Option<(u64, usize)> {
      let channel = self.seen.get(&id)?.channel?;
      run_in(self.order.get(&channel)?, id, |id| self.is_deleted(id))
   }
}

/// The run of consecutive `deleted` ids in `ids` holding `id`, as its first id
/// and length.
fn run_in(ids: &BTreeSet<u64>, id: u64, deleted: impl Fn(u64) -> bool) -> Option<(u64, usize)> {
   if !ids.contains(&id) || !deleted(id) {
      return None;
   }
   let first = ids
      .range(..id)
      .rev()
      .take_while(|&&id| deleted(id))
      .last()
      .copied()
      .unwrap_or(id);
   let count = ids.range(first..).take_while(|&&id| deleted(id)).count();
   Some((first, count))
}

/// Asks again where every message's run starts, since a delete or a page of
/// history can join or split runs.
fn refold() {
   COLLAPSE.with_borrow(|decorator| {
      if let Some(decorator) = decorator.as_ref() {
         decorator.invalidate(None);
      }
   });
}

/// Folds runs of deleted messages while `on`. Hosts without the decoration
/// leave them as they are.
fn set_collapse(on: bool) {
   let decorator = on
      .then(|| decorate(Hook::Collapse.into(), Decoration::CollapseMessages.name(), 0).ok())
      .flatten();
   COLLAPSE.set(decorator);
}

fn is_desktop() -> bool {
   matches!(
      running_on(),
      Platform::Windows | Platform::Linux | Platform::Macos
   )
}

fn ids(text: &str) -> Vec<String> {
   text
      .split(|c: char| c == ',' || c.is_ascii_whitespace())
      .filter(|part| !part.is_empty())
      .map(String::from)
      .collect()
}

fn ignored_place(author: Option<u64>, channel: Option<u64>, guild: Option<u64>) -> bool {
   let options = Options::load();
   let users = ids(&options.ignore_users);
   let channels = ids(&options.ignore_channels);
   let guilds = ids(&options.ignore_guilds);
   (author.is_some_and(|id| users.contains(&id.to_string())))
      || (options.ignore_self && author.is_some() && author == current_user())
      || (channel.is_some_and(|id| ignored_channel(id, &channels)))
      || (guild.is_some_and(|id| guilds.contains(&id.to_string())))
}

/// Whether `channel` or the channel directly above it is in `channels`. A
/// parent not looked up yet counts as not ignored, and the lookup runs once the
/// current call returns.
fn ignored_channel(channel: u64, channels: &[String]) -> bool {
   if channels.is_empty() {
      return false;
   }
   if channels.contains(&channel.to_string()) {
      return true;
   }
   PARENTS.with_borrow_mut(|parents| {
      match parents.get(&channel) {
         Some(Parent::Under(parent)) => channels.contains(&parent.to_string()),
         Some(Parent::Top | Parent::Looking) => false,
         None => {
            parents.insert(channel, Parent::Looking);
            defer(Hook::Parent.into(), channel);
            false
         },
      }
   })
}

async fn look_up_parent(channel: u64) {
   let rows = sql(
      "SELECT CAST(v AS TEXT) AS v FROM channels WHERE k LIKE ? LIMIT 1".to_owned(),
      vec![format!("%:{channel:020}")],
   )
   .await;
   let found = rows.ok().and_then(|rows| {
      match rows.rows.into_iter().next()?.into_iter().next()? {
         Cell::Text(text) => Some(text),
         _ => None,
      }
   });
   PARENTS.with_borrow_mut(|parents| {
      match found.as_deref().and_then(Value::parse) {
         Some(value) => {
            let parent = value.get("parent_id").and_then(|id| id.unsigned());
            parents.insert(channel, parent.map_or(Parent::Top, Parent::Under));
         },
         // Not cached yet, so a later message asks again.
         None => {
            parents.remove(&channel);
         },
      }
   });
}

/// The channel whose log a chat menu clears: a user's is your DM with them,
/// looked up once the current call returns when not known yet.
fn chat_channel(chat: Chat) -> Option<u64> {
   if chat.kind != ChatKind::User {
      return chat.channel;
   }
   let user = chat.user?;
   DMS.with_borrow_mut(|dms| {
      match dms.get(&user) {
         Some(Dm::Channel(channel)) => Some(*channel),
         Some(Dm::Looking) => None,
         None => {
            dms.insert(user, Dm::Looking);
            defer(Hook::Dm.into(), user);
            None
         },
      }
   })
}

async fn look_up_dm(user: u64) {
   // DMs sit under the empty guild, `type` 1 with their one recipient.
   let rows = sql(
      "SELECT k FROM channels WHERE k LIKE '00000000000000000000:%' \
       AND json_extract(CAST(v AS TEXT), '$.type') = 1 \
       AND CAST(json_extract(CAST(v AS TEXT), '$.recipient_ids[0]') AS TEXT) = ? LIMIT 1"
         .to_owned(),
      vec![user.to_string()],
   )
   .await;
   let channel = rows.ok().and_then(|rows| {
      match rows.rows.into_iter().next()?.into_iter().next()? {
         Cell::Text(key) => key.rsplit(':').next()?.parse::<u64>().ok(),
         _ => None,
      }
   });
   DMS.with_borrow_mut(|dms| {
      match channel {
         Some(channel) => {
            dms.insert(user, Dm::Channel(channel));
         },
         // No DM yet, or the query failed, so a later menu asks again.
         None => {
            dms.remove(&user);
         },
      }
   });
}

fn ignored(message: &Message) -> bool {
   let options = Options::load();
   if message.flags().contains(MessageFlags::EPHEMERAL) {
      return true;
   }
   if options.ignore_bots && message.author().is_some_and(|author| author.bot()) {
      return true;
   }
   ignored_place(
      message.author().and_then(|author| author.id()),
      message.channel(),
      message.guild(),
   )
}

/// Whether to log `message`, noting it as skipped when not.
fn logged(message: &Message) -> bool {
   if !ignored(message) {
      return true;
   }
   if let Some(id) = message.id() {
      STATE.with_borrow_mut(|state| state.skip(id));
   }
   false
}

const UNUSED_FIELDS: [&str; 14] = [
   "referenced_message",
   "member",
   "mentions",
   "mention_roles",
   "mention_channels",
   "reactions",
   "interaction",
   "interaction_metadata",
   "components",
   "resolved",
   "thread",
   "application",
   "activity",
   "call",
];

const UNUSED_AUTHOR_FIELDS: [&str; 5] = [
   "avatar_decoration_data",
   "collectibles",
   "clan",
   "primary_guild",
   "display_name_styles",
];

/// A copy of the message without what a restore never draws. `message.json()`
/// is the live payload, so the fields come off a parsed copy.
fn slim_json(message: &Message) -> Option<String> {
   let copy = sunbird::plugin::json::Value::parse(&message.json().to_text())?;
   for key in UNUSED_FIELDS {
      copy.remove(key);
   }
   if let Some(author) = copy.get("author") {
      for key in UNUSED_AUTHOR_FIELDS {
         author.remove(key);
      }
   }
   Some(copy.to_text())
}

fn remember(message: &Message) {
   let Some(id) = message.id() else {
      return;
   };
   let Some(content) = message.content() else {
      return;
   };
   STATE.with_borrow_mut(|state| {
      let entry = state.slot(id);
      entry.content = content;
      entry.attachments = message
         .attachments()
         .iter()
         .filter_map(|attachment| {
            Some(AttachmentData {
               id:       attachment.id()?,
               filename: attachment.filename().unwrap_or_default(),
            })
         })
         .collect();
      entry.channel = message.channel().or(entry.channel);
      entry.guild = message.guild().or(entry.guild);
      entry.author = message
         .author()
         .and_then(|author| author.id())
         .or(entry.author);
      entry.message = slim_json(message);
   });
}

fn last_at(entry: &Entry) -> u64 {
   let mut at = entry.deleted_at.unwrap_or(0);
   for change in &entry.changes {
      at = at.max(change.at);
   }
   at
}

fn has_history(entry: &Entry) -> bool {
   entry.deleted_at.is_some() || !entry.changes.is_empty() || !entry.readded.is_empty()
}

fn save() {
   let Some(account) = STATE.with_borrow(|state| state.account) else {
      return;
   };
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let oldest_kept = cutoff(&options);
   let mut rows = STATE.with_borrow(|state| {
      let mut rows = state
         .seen
         .iter()
         .filter(|(_, entry)| has_history(entry) && last_at(entry) >= oldest_kept)
         .map(|(id, entry)| {
            SavedRow {
               id:          id.to_owned(),
               content:     entry.content.clone(),
               attachments: entry.attachments.clone(),
               changes:     entry.changes.clone(),
               deleted_at:  entry.deleted_at,
               channel:     entry.channel,
               guild:       entry.guild,
               author:      entry.author,
               message:     if entry.deleted_at.is_some() {
                  entry.message.clone()
               } else {
                  None
               },
               readded:     entry.readded.clone(),
            }
         })
         .collect::<Vec<_>>();
      rows.sort_by_key(last_at_row);
      if rows.len() > SAVED_LIMIT {
         rows = rows.split_off(rows.len() - SAVED_LIMIT);
      }
      rows
   });
   while !rows.is_empty() && rows.to_json().len() > SAVED_CHARS {
      let drop = rows.len().div_ceil(8);
      rows.drain(..drop);
   }
   let key = format!("{SAVED}{account}");
   if rows.is_empty() {
      storage::delete(&key);
      return;
   }
   if let Err(err) = storage::set(&key, &rows.to_json()) {
      write(Level::Warn, &format!("saving history: {err}"));
   }
}

fn last_at_row(row: &SavedRow) -> u64 {
   let mut at = row.deleted_at.unwrap_or(0);
   for change in &row.changes {
      at = at.max(change.at);
   }
   at
}

fn erase() {
   for key in storage::keys() {
      if key.starts_with(SAVED) {
         storage::delete(&key);
      }
   }
}

fn cutoff(options: &Options) -> u64 {
   let days = if options.days_to_keep.is_finite() {
      options.days_to_keep.max(0.0).floor() as u64
   } else {
      30
   };
   if days > 0 {
      now().saturating_sub(days * DAY)
   } else {
      0
   }
}

fn bind(id: Option<u64>) {
   let Some(id) = id else {
      return;
   };
   let state = STATE.with_borrow_mut(|state| {
      if state.account == Some(id) {
         return None;
      }
      if state.account.is_some() {
         state.seen.clear();
      }
      state.account = Some(id);
      Some(())
   });
   if state.is_none() {
      return;
   }
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let key = format!("{SAVED}{id}");
   let Some(text) = storage::get(&key) else {
      return;
   };
   let Some(rows) = Vec::<SavedRow>::parse(&text) else {
      return;
   };
   let oldest_kept = cutoff(&options);
   STATE.with_borrow_mut(|state| {
      for row in rows {
         if state.seen.contains_key(&row.id) || last_at_row(&row) < oldest_kept {
            continue;
         }
         if !row.changes.iter().all(|change| change.at > 0) {
            continue;
         }
         if ignored_place(row.author, row.channel, row.guild) {
            continue;
         }
         let message = row.message.filter(|message| {
            sunbird::plugin::json::Value::parse(message)
               .is_some_and(|value| value.get("id").and_then(|id| id.unsigned()) == Some(row.id))
         });
         state.seen.insert(row.id, Entry {
            content: row.content,
            attachments: row.attachments,
            changes: row.changes,
            deleted_at: row.deleted_at,
            channel: row.channel,
            guild: row.guild,
            author: row.author,
            message,
            repainted: false,
            readded: row.readded,
         });
      }
   });
}

fn read_account() {
   bind(current_user());
}

/// `at` as the device's local time of day.
fn clock(at: u64) -> String {
   local_clock(at, utc_offset(at))
}

fn local_clock(at: u64, offset: i32) -> String {
   let secs = (at / 1000).saturating_add_signed(i64::from(offset));
   let hour = (secs / 3600) % 24;
   let minute = (secs / 60) % 60;
   format!("{hour:02}:{minute:02}")
}

/// When Discord says `message` was edited, in milliseconds since the Unix
/// epoch.
fn edited_at(message: &Message) -> Option<u64> {
   iso_millis(&message.json().get("edited_timestamp")?.text()?)
}

/// An ISO 8601 time like Discord's `2026-12-01T18:04:05.123000+00:00`.
fn iso_millis(text: &str) -> Option<u64> {
   let field = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
   let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
   let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
   if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
      return None;
   }
   let rest = text.get(19..)?;
   let (fraction, zone) = rest.strip_prefix('.').map_or(("", rest), |after| {
      after.split_at(after.bytes().take_while(u8::is_ascii_digit).count())
   });
   let millis = fraction
      .bytes()
      .chain(std::iter::repeat(b'0'))
      .take(3)
      .fold(0, |value, digit| value * 10 + i64::from(digit - b'0'));
   let offset = match zone.as_bytes().first() {
      None | Some(b'Z' | b'z') => 0,
      Some(sign @ (b'+' | b'-')) => {
         let hours = zone.get(1..3)?.parse::<i64>().ok()?;
         let minutes = zone.get(4..6)?.parse::<i64>().ok()?;
         let offset = hours * 3600 + minutes * 60;
         if *sign == b'-' { -offset } else { offset }
      },
      Some(_) => return None,
   };
   // Days from 1970-01-01, after Howard Hinnant's days_from_civil.
   let shifted = if month <= 2 { year - 1 } else { year };
   let era = shifted.div_euclid(400);
   let year_of_era = shifted - era * 400;
   let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
   let days = era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year
      - 719_468;
   let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
   u64::try_from(seconds * 1000 + millis).ok()
}

fn styled(text: String, color: Option<u32>) -> StyledPiece {
   StyledPiece {
      text,
      color,
      background: None,
      style: PieceStyle::empty(),
   }
}

/// `argb` at 80% brightness, Vencord's dimming of edit history.
fn dimmed(argb: u32) -> u32 {
   let [a, r, g, b] = argb.to_be_bytes();
   let dim = |channel: u8| u8::try_from(u16::from(channel) * 4 / 5).unwrap_or(channel);
   u32::from_be_bytes([a, dim(r), dim(g), dim(b)])
}

/// The earlier versions as lines, their markdown drawn, red on a deleted
/// message. Uncolored text is the theme's, which the client dims.
fn history_pieces(entry: &Entry, red: bool) -> Vec<StyledPiece> {
   let base = red.then_some(dimmed(RED));
   let link = dimmed(if red { RED_LINK } else { LINK });
   let mut pieces = Vec::new();
   for (at, change) in entry.changes.iter().enumerate() {
      if at > 0 {
         pieces.push(styled("\n".to_owned(), base));
      }
      if change.removed {
         pieces.push(styled(
            format!("Removed {} · {}", change.text, clock(change.at)),
            base,
         ));
         continue;
      }
      if change.text.is_empty() {
         pieces.push(styled("(empty)".to_owned(), base));
      }
      pieces.extend(markdown::parse(&change.text).into_iter().map(|run| {
         let mut style = PieceStyle::empty();
         style.set(PieceStyle::BOLD, run.style.bold);
         style.set(PieceStyle::ITALIC, run.style.italic);
         style.set(PieceStyle::MONOSPACE, run.style.code);
         style.set(PieceStyle::STRIKETHROUGH, run.style.strike);
         StyledPiece {
            text: run.text,
            color: if run.style.link { Some(link) } else { base },
            background: if run.style.code {
               Some(CODE_BG)
            } else {
               run.style.spoiler.then_some(SPOILER_BG)
            },
            style,
         }
      }));
      pieces.push(styled(format!(" · edited {}", clock(change.at)), base));
   }
   pieces
}

fn is_deleted(id: u64) -> bool {
   STATE.with_borrow(|state| {
      state
         .seen
         .get(&id)
         .is_some_and(|entry| entry.deleted_at.is_some())
   })
}

fn mark_deleted(id: u64, channel: Option<u64>, guild: Option<u64>) -> bool {
   let entry = STATE.with_borrow_mut(|state| {
      if state.skipped.contains(&id) {
         return None;
      }
      if let Some(entry) = state.seen.get(&id)
         && entry.deleted_at.is_none()
         && ignored_place(
            entry.author,
            entry.channel.or(channel),
            entry.guild.or(guild),
         )
      {
         return None;
      }
      if let std::collections::hash_map::Entry::Vacant(entry) = state.seen.entry(id) {
         if !is_desktop() || ignored_place(None, channel, guild) {
            return None;
         }
         entry.insert(Entry {
            channel,
            guild,
            ..Entry::default()
         });
         if state.seen.len() > LIMIT {
            let oldest = state.seen.keys().next().copied();
            if let Some(oldest) = oldest {
               state.seen.remove(&oldest);
            }
         }
      }
      state.seen.get_mut(&id).map(|entry| {
         if entry.deleted_at.is_none() {
            entry.deleted_at = Some(now());
            true
         } else {
            false
         }
      })
   });
   let Some(changed) = entry else {
      return false;
   };
   if changed {
      refold();
      DELETED.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(id));
         }
      });
      invalidate_gray(id);
      let has_changes = STATE.with_borrow(|state| {
         state
            .seen
            .get(&id)
            .is_some_and(|entry| !entry.changes.is_empty())
      });
      if has_changes {
         HISTORY.with_borrow(|decorator| {
            if let Some(decorator) = decorator.as_ref() {
               decorator.invalidate(Some(id));
            }
         });
      }
   }
   if is_desktop() && channel.is_some() {
      let repainted = STATE.with_borrow_mut(|state| {
         let entry = state.seen.get_mut(&id);
         let Some(entry) = entry else {
            return false;
         };
         if entry.repainted {
            return false;
         }
         entry.repainted = true;
         true
      });
      if repainted {
         let payload = Repainted {
            id,
            channel_id: channel,
            guild_id: guild,
         };
         let _ = enqueue(Event::MessageUpdate.name(), &payload.to_json());
      }
   }
   true
}

fn clear_saved() {
   let ids = STATE.with_borrow_mut(|state| {
      let mut ids = Vec::new();
      for (id, entry) in state.seen.iter() {
         if has_history(entry) {
            ids.push(*id);
         }
      }
      for id in &ids {
         state.seen.remove(id);
      }
      ids
   });
   refold();
   for id in &ids {
      HISTORY.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(*id));
         }
      });
      DELETED.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(*id));
         }
      });
      invalidate_gray(*id);
   }
   // `storage::delete` reports no disk failure, and `set` does.
   if let Some(account) = STATE.with_borrow(|state| state.account)
      && let Err(err) = storage::set(&format!("{SAVED}{account}"), "[]")
   {
      write(Level::Warn, &format!("clearing history: {err}"));
      toast("Couldn't clear the saved history");
      return;
   }
   toast("Cleared the saved history");
}

fn query_pairs(request: &DiscordRequest) -> Vec<(String, String)> {
   request.query.clone()
}

fn deleted_in(
   channel_id: u64,
   page: &[sunbird::plugin::json::Value],
   query: &[(String, String)],
) -> Vec<sunbird::plugin::json::Value> {
   let options = Options::load();
   if !options.keep_deleted {
      return Vec::new();
   }
   let limit = query
      .iter()
      .find(|(key, _)| key == "limit")
      .and_then(|(_, value)| value.parse::<usize>().ok())
      .unwrap_or(50);
   let full = page.len() >= limit;
   let span = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<Vec<_>>();
   let oldest = span.iter().copied().min();
   let newest = span.iter().copied().max();
   let before = query
      .iter()
      .find(|(key, _)| key == "before")
      .map(|(_, value)| value.clone());
   let after = query
      .iter()
      .find(|(key, _)| key == "after")
      .map(|(_, value)| value.clone());
   let around = query
      .iter()
      .find(|(key, _)| key == "around")
      .map(|(_, value)| value.clone());
   let mut low = if full { oldest } else { None };
   let mut high: Option<u64> = None;
   if let Some(after) = after {
      if let Ok(after) = after.parse::<u64>() {
         low = Some(after);
         high = if full { newest } else { None };
      }
   } else if let Some(before) = before {
      if let Ok(before) = before.parse::<u64>() {
         high = Some(before);
      }
   } else if around.is_some() {
      low = oldest;
      high = newest;
   }
   let shown = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<HashSet<_>>();
   STATE.with_borrow(|state| {
      state
         .seen
         .iter()
         .filter(|(id, entry)| {
            if entry.deleted_at.is_none() {
               return false;
            }
            if entry.channel != Some(channel_id) {
               return false;
            }
            if shown.contains(id) {
               return false;
            }
            let at = **id;
            (low.is_none() || at > low.unwrap()) && (high.is_none() || at < high.unwrap())
         })
         .filter_map(|(_, entry)| {
            entry
               .message
               .clone()
               .and_then(|text| sunbird::plugin::json::Value::parse(&text))
         })
         .collect()
   })
}

fn newest_first(
   a: &sunbird::plugin::json::Value,
   b: &sunbird::plugin::json::Value,
) -> std::cmp::Ordering {
   let a_id = a.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   let b_id = b.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   b_id.cmp(&a_id)
}

fn invalidate(id: u64) {
   for decorator in [&HISTORY, &DELETED] {
      decorator.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(id));
         }
      });
   }
   invalidate_gray(id);
}

/// The collapse decoration's pieces: the run's first message id, then that
/// message's folded and open labels.
fn collapse_pieces(id: Snowflake) -> Option<Rendered> {
   let (first, count) = STATE.with_borrow(|state| state.run(id))?;
   let mut pieces = vec![first.to_string()];
   if first == id {
      let label = if count == 1 {
         "1 deleted message".to_owned()
      } else {
         format!("{count} deleted messages")
      };
      pieces.push(format!("{label} · Show"));
      pieces.push(format!("{label} · Hide"));
   }
   Some(Rendered {
      pieces: pieces
         .into_iter()
         .map(|text| {
            Piece {
               text,
               color: None,
               icons: Vec::new(),
            }
         })
         .collect(),
      tint:   None,
   })
}

/// What the grayscale decorations read: one piece per id.
fn gray(ids: Vec<u64>) -> Rendered {
   Rendered {
      pieces: ids
         .into_iter()
         .map(|id| {
            Piece {
               text:  id.to_string(),
               color: None,
               icons: Vec::new(),
            }
         })
         .collect(),
      tint:   None,
   }
}

fn invalidate_gray(id: u64) {
   GRAY.with_borrow(|gray| {
      for decorator in gray {
         decorator.invalidate(Some(id));
      }
   });
}

/// Vencord's "Clear Message History": a deleted message leaves the chat for
/// good, and an edited one loses its earlier versions and the attachments put
/// back after an edit removed them.
fn clear_history(id: u64, message: &Message) {
   if clear_entry(id, Some(message)) {
      save();
   }
}

/// Vencord's "Clear Message Log": [`clear_history`] on every message logged in
/// `channel`.
fn clear_chat(channel: u64) {
   let ids = STATE.with_borrow(|state| {
      state
         .seen
         .iter()
         .filter(|(_, entry)| entry.channel == Some(channel) && has_history(entry))
         .map(|(id, _)| *id)
         .collect::<Vec<_>>()
   });
   for &id in &ids {
      clear_entry(id, None);
   }
   if !ids.is_empty() {
      save();
   }
}

/// Whether any message logged in `channel` has history to clear.
fn chat_has_history(channel: u64) -> bool {
   STATE.with_borrow(|state| {
      state
         .seen
         .values()
         .any(|entry| entry.channel == Some(channel) && has_history(entry))
   })
}

/// [`clear_history`] but for saving, `message` being Phoenix's copy when a
/// menu on it asked. Whether `id` was logged.
fn clear_entry(id: u64, message: Option<&Message>) -> bool {
   let Some(entry) = STATE.with_borrow_mut(|state| {
      state.plain.remove(&id);
      let entry = state.seen.get(&id)?.clone();
      if entry.deleted_at.is_some() {
         state.seen.remove(&id);
      } else if let Some(kept) = state.seen.get_mut(&id) {
         kept.changes.clear();
         kept.readded.clear();
         kept
            .attachments
            .retain(|attachment| !entry.readded.contains(&attachment.id));
         kept.message = kept.message.as_deref().and_then(|text| {
            let value = Value::parse(text)?;
            strip_attachments(&value, &entry.readded);
            Some(value.to_text())
         });
      }
      Some(entry)
   }) else {
      return false;
   };
   invalidate(id);
   if entry.deleted_at.is_some() {
      refold();
      let Some(channel) = entry.channel.or_else(|| message?.channel()) else {
         return true;
      };
      let deleted = DeleteEvent {
         id:         id.to_string(),
         channel_id: channel.to_string(),
         guild_id:   entry
            .guild
            .or_else(|| message?.guild())
            .map(|id| id.to_string()),
      };
      let _ = enqueue(Event::MessageDelete.name(), &deleted.to_json());
      return true;
   }
   if entry.readded.is_empty() {
      return true;
   }
   // The menu's copy is Phoenix's full message, else the logged one, which
   // already holds what was put back.
   let Some(full) = message
      .and_then(|message| Value::parse(&message.json().to_text()))
      .filter(|value| value.get("attachments").is_some() && value.get("channel_id").is_some())
      .or_else(|| entry.message.as_deref().and_then(Value::parse))
   else {
      return true;
   };
   strip_attachments(&full, &entry.readded);
   if full.get("guild_id").is_none()
      && let Some(guild) = entry.guild
   {
      full.set("guild_id", &guild.to_string().to_json());
   }
   let _ = enqueue(Event::MessageUpdate.name(), &full.to_text());
   true
}

/// Takes the attachments in `ids` off `message`.
fn strip_attachments(message: &Value, ids: &[u64]) {
   let kept = message
      .get("attachments")
      .map(|value| value.items())
      .unwrap_or_default()
      .into_iter()
      .filter(|attachment| {
         !attachment
            .get("id")
            .and_then(|id| id.unsigned())
            .is_some_and(|id| ids.contains(&id))
      })
      .collect::<Vec<_>>();
   message.set("attachments", &kept.to_json());
}

/// Fills `referenced_message` on a reply to a logged deleted message, which
/// Discord sends as `null` once the parent is gone, so the preview keeps the
/// parent's text after a reload. True when it filled one.
fn fill_reply(message: &Value) -> bool {
   let missing = message
      .get("referenced_message")
      .is_none_or(|parent| parent.kind() == sunbird::plugin::json::Kind::Null);
   let Some(parent) = message
      .get("message_reference")
      .and_then(|reference| reference.get("message_id"))
      .and_then(|id| id.unsigned())
   else {
      return false;
   };
   if !missing {
      return false;
   }
   let stored = STATE.with_borrow(|state| {
      let entry = state.seen.get(&parent)?;
      entry.deleted_at?;
      entry.message.clone()
   });
   stored.is_some_and(|stored| message.set("referenced_message", &stored))
}

/// One version of an edited message on the history page: when it became the
/// text, if known, and the text.
#[derive(Debug, PartialEq, Eq)]
struct Version {
   since: Option<u64>,
   text:  String,
}

/// The logged versions, oldest first, ending with `current`. Each earlier text
/// stood from the edit before it, the first from `sent`.
fn versions(changes: &[Change], current: &str, sent: Option<u64>) -> Vec<Version> {
   let mut since = sent;
   let mut out = Vec::with_capacity(changes.len() + 1);
   for edit in changes.iter().filter(|change| !change.removed) {
      out.push(Version {
         since,
         text: edit.text.clone(),
      });
      since = Some(edit.at);
   }
   out.push(Version {
      since,
      text: current.to_owned(),
   });
   out
}

/// `at` as the device's local date and time, `2026-12-03 18:04`.
fn stamp(at: u64) -> String {
   local_stamp(at, utc_offset(at))
}

fn local_stamp(at: u64, offset: i32) -> String {
   let secs = (at / 1000).saturating_add_signed(i64::from(offset));
   let days = i64::try_from(secs / 86_400).unwrap_or(0);
   // Howard Hinnant's civil_from_days.
   let shifted = days + 719_468;
   let era = shifted.div_euclid(146_097);
   let day_of_era = shifted - era * 146_097;
   let year_of_era =
      (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
   let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
   let month_index = (5 * day_of_year + 2) / 153;
   let day = day_of_year - (153 * month_index + 2) / 5 + 1;
   let month = if month_index < 10 {
      month_index + 3
   } else {
      month_index - 9
   };
   let year = year_of_era + era * 400 + i64::from(month <= 2);
   format!(
      "{year:04}-{month:02}-{day:02} {:02}:{:02}",
      (secs / 3600) % 24,
      (secs / 60) % 60
   )
}

/// `text` split into runs the page draws in one style each: fenced code as
/// code, `#` headings as headings, quotes and `-#` subtext as muted, and the
/// rest as body text with its inline markers left in.
fn blocks(text: &str) -> Vec<(TextStyle, String)> {
   let mut out: Vec<(TextStyle, String)> = Vec::new();
   let mut fenced = false;
   for line in text.split('\n') {
      if line.trim_start().starts_with("```") {
         fenced = !fenced;
         continue;
      }
      let (style, line) = if fenced {
         (TextStyle::Code, line)
      } else if let Some(rest) = ["### ", "## ", "# "]
         .iter()
         .find_map(|marker| line.strip_prefix(marker))
      {
         (TextStyle::Heading, rest)
      } else if let Some(rest) = line.strip_prefix("> ").or_else(|| line.strip_prefix("-# ")) {
         (TextStyle::Muted, rest)
      } else {
         (TextStyle::Body, line)
      };
      match out.last_mut() {
         Some((last, run)) if *last == style && style != TextStyle::Heading => {
            run.push('\n');
            run.push_str(line);
         },
         _ => out.push((style, line.to_owned())),
      }
   }
   out.retain(|(_, run)| !run.is_empty());
   out
}

fn text_node(value: String, style: TextStyle) -> Result<Node, String> {
   Node::create(
      Hook::HistoryPage.into(),
      &Component::Text(Text {
         value,
         style,
         color: None,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

fn column(gap: Space) -> Result<Node, String> {
   Node::create(
      Hook::HistoryPage.into(),
      &Component::Column(Stack {
         gap,
         align: Align::Stretch,
         wrap: false,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

/// Vencord's "Message Edit History": every logged version of message `id`,
/// newest first, each under the time it became the text.
fn open_history(id: u64, message: &Message) -> Result<(), String> {
   let entry = STATE
      .with_borrow(|state| state.seen.get(&id).cloned())
      .ok_or("not logged")?;
   let current = message.content().unwrap_or(entry.content);
   let sent = message
      .json()
      .get("timestamp")
      .and_then(|at| at.text())
      .and_then(|at| iso_millis(&at));
   let root = column(Space::Lg)?;
   let shown = versions(&entry.changes, &current, sent);
   let last = shown.len() - 1;
   for (index, version) in shown.into_iter().enumerate().rev() {
      let section = column(Space::Xs)?;
      let when = version.since.map_or_else(
         || "Before logging".to_owned(),
         |at| {
            let verb = if index == 0 { "Sent" } else { "Edited" };
            format!("{verb} {}", stamp(at))
         },
      );
      let label = if index == last {
         format!("{when} · current")
      } else {
         when
      };
      section.insert(&text_node(label, TextStyle::Label)?, None);
      let runs = blocks(&version.text);
      if runs.is_empty() {
         section.insert(&text_node("(empty)".to_owned(), TextStyle::Muted)?, None);
      }
      for (style, run) in runs {
         section.insert(&text_node(run, style)?, None);
      }
      root.insert(&section, None);
   }
   let mounted = open_page("Message Edit History", &root).map_err(|err| err.name().to_owned())?;
   PAGE.set(Some(mounted));
   Ok(())
}

struct MessageLogger;

#[sunbird_sdk::plugin(
   grants: [rewrite, discord_write],
   description: "Keeps deleted messages and edit history",
   version: "0.6.0",
   author: "amaanq",
   tags: Hook,
   settings: Options,
)]
impl Plugin for MessageLogger {
   async fn init() -> Result<(), String> {
      let options = Options::load();
      if !options.keep_across_restarts {
         erase();
      }

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let hooks = vec![
         intercept(Hook::Create.into(), Event::MessageCreate.name(), all)?,
         intercept(Hook::Update.into(), Event::MessageUpdate.name(), all)?,
         intercept(Hook::Delete.into(), Event::MessageDelete.name(), all)?,
         intercept(Hook::Bulk.into(), Event::MessageDeleteBulk.name(), all)?,
         subscribe(Hook::Ready.into(), Event::Ready.name(), all)?,
      ];
      // Loaders without styled decorations get the plain lines and tint.
      let styled = |tag: Hook| {
         decorate(tag.into(), Decoration::MessageStyled.name(), 1)
            .or_else(|_| decorate(tag.into(), Decoration::MessageContent.name(), 1))
      };
      let history = styled(Hook::History)?;
      let deleted = styled(Hook::Deleted)?;
      HISTORY.set(Some(history));
      DELETED.set(Some(deleted));
      GRAY.set(
         [
            (Hook::GrayMedia, Decoration::GrayscaleMedia),
            (Hook::GrayFiles, Decoration::GrayscaleAttachments),
         ]
         .into_iter()
         .filter_map(|(tag, place)| decorate(tag.into(), place.name(), 0).ok())
         .collect(),
      );
      set_collapse(options.collapse_deleted);
      let action = |tag: Hook, label: &str, icon: &str, danger: bool| {
         add_message_action(tag.into(), &MessageAction {
            row:         Choice {
               label: label.to_owned(),
               icon: Some(Icon::Mana(icon.to_owned())),
               danger,
            },
            priority:    0,
            conditional: true,
            children:    Vec::new(),
         })
      };
      ACTIONS.set(vec![
         action(
            Hook::Highlight,
            "Toggle Deleted Highlight",
            "ChatEye",
            false,
         )?,
         action(Hook::Clear, "Clear Message History", "PaperClock", true)?,
      ]);
      // Phones and Desktop builds whose menu items aren't found refuse it, and
      // the rows only stay there.
      HIDING.set(hide_message_items(Hook::Items.into()).ok());
      // Vencord's hover bar button, alone on deleted messages. Phones and builds without the
      // bar refuse both, which leaves the menu rows.
      if let Ok(button) = add_hover_action(Hook::HoverClear.into(), &MessageAction {
         row:         Choice {
            label:  "Clear history".to_owned(),
            icon:   Some(Icon::Mana("PaperClock".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: true,
         children:    Vec::new(),
      }) {
         ACTIONS.with_borrow_mut(|actions| actions.push(button));
         HOVER_ONLY.set(hide_hover_buttons(Hook::HoverOnly.into()).ok());
      }
      // Phones and Desktop builds whose chat menus aren't found refuse it.
      CHAT_ACTION.set(
         add_chat_action(
            Hook::ClearChat.into(),
            &Choice {
               label:  "Clear Message Log".to_owned(),
               icon:   None,
               danger: true,
            },
            true,
         )
         .ok(),
      );

      let messages_get = intercept_responses(Hook::MessagesGet.into(), &Route {
         method:   Some(Method::Get),
         endpoint: Api::Messages.into(),
      });
      let delete_confirm = intercept_responses(Hook::DeleteConfirm.into(), &Route {
         method:   Some(Method::Delete),
         endpoint: Endpoint::Path(Pattern {
            prefix: "/channels/".to_owned(),
            suffix: None,
         }),
      });
      INTERCEPTORS.set(vec![messages_get, delete_confirm]);
      HOOKS.set(hooks);
      // Windows Desktop only; elsewhere they refuse and the plugin goes
      // without.
      GATES.set(
         [
            skip_edit_last(Hook::SkipEdit.into()),
            add_edited_click(Hook::Edited.into()),
         ]
         .into_iter()
         .filter_map(Result::ok)
         .collect(),
      );

      define_settings();
      read_account();
      Ok(())
   }

   fn rewrite(tag: Hook, payload: &Payload) -> exports::sunbird::plugin::rewrite_handler::Verdict {
      use exports::sunbird::plugin::rewrite_handler::Verdict;
      match tag {
         Hook::Create => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            if let (Some(id), Some(channel)) = (message.id(), message.channel()) {
               STATE.with_borrow_mut(|state| state.note(channel, id));
            }
            if message.id().is_some() && message.content().is_some() && logged(&message) {
               remember(&message);
            }
            let value = payload.json();
            if fill_reply(&value) {
               let _ = set_raw_json(payload, &value.to_text());
            }
            Verdict::Keep
         },
         Hook::Update => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            let Some(id) = message.id() else {
               return Verdict::Keep;
            };
            let Some(channel) = message.channel() else {
               return Verdict::Keep;
            };
            let Some(content) = message.content() else {
               return Verdict::Keep;
            };
            if !logged(&message) {
               return Verdict::Keep;
            }
            let old = STATE.with_borrow(|state| state.seen.get(&id).cloned());
            let at = edited_at(&message).unwrap_or_else(now);
            let options = Options::load();
            let mut readded = old
               .as_ref()
               .map(|entry| entry.readded.clone())
               .unwrap_or_default();
            let mut removed = Vec::new();
            if let Some(old) = &old {
               let kept = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| attachment.id())
                  .collect::<HashSet<_>>();
               for attachment in &old.attachments {
                  if !kept.contains(&attachment.id) {
                     removed.push(attachment.clone());
                  }
               }
            }
            let mut changes = old
               .as_ref()
               .map(|entry| entry.changes.clone())
               .unwrap_or_default();
            let known = changes.len();
            if options.log_edits
               && let Some(old) = &old
               && old.content != content
            {
               changes.push(Change {
                  text: old.content.clone(),
                  removed: false,
                  at,
               });
            }
            if !removed.is_empty() && options.keep_attachments {
               let original = old
                  .as_ref()
                  .and_then(|entry| entry.message.as_deref())
                  .and_then(sunbird::plugin::json::Value::parse)
                  .and_then(|value| value.get("attachments"))
                  .map(|value| value.items())
                  .unwrap_or_default();
               let value = payload.json();
               let mut attachments = value
                  .get("attachments")
                  .map(|value| value.items())
                  .unwrap_or_default();
               attachments.extend(original.into_iter().filter(|attachment| {
                  attachment
                     .get("id")
                     .and_then(|id| id.unsigned())
                     .is_some_and(|id| removed.iter().any(|gone| gone.id == id))
               }));
               value.set("attachments", &attachments.to_json());
               let _ = set_raw_json(payload, &value.to_text());
               // Discord's later updates lack what was put back, so only new
               // removals log.
               let fresh = removed
                  .iter()
                  .filter(|attachment| !readded.contains(&attachment.id))
                  .map(|attachment| attachment.filename.clone())
                  .collect::<Vec<_>>();
               if !fresh.is_empty() {
                  changes.push(Change {
                     text: fresh.join(", "),
                     removed: true,
                     at,
                  });
               }
               readded.extend(
                  removed
                     .iter()
                     .map(|attachment| attachment.id)
                     .filter(|id| !readded.contains(id))
                     .collect::<Vec<_>>(),
               );
            }
            let changed = changes.len() != known;
            if changes.len() > CHANGES_LIMIT {
               changes.drain(..changes.len() - CHANGES_LIMIT);
            }
            STATE.with_borrow_mut(|state| {
               let entry = state.slot(id);
               entry.content = content;
               entry.attachments = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| {
                     Some(AttachmentData {
                        id:       attachment.id()?,
                        filename: attachment.filename().unwrap_or_default(),
                     })
                  })
                  .collect();
               entry.channel = Some(channel);
               entry.guild = message.guild().or(entry.guild);
               entry.author = message
                  .author()
                  .and_then(|author| author.id())
                  .or(entry.author);
               entry.message = slim_json(&message);
               entry.changes = changes.clone();
               entry.readded = readded;
            });
            if old.is_some() {
               HISTORY.with_borrow(|decorator| {
                  if let Some(decorator) = decorator.as_ref() {
                     decorator.invalidate(Some(id));
                  }
               });
               invalidate_gray(id);
            }
            if changed {
               save();
            }
            Verdict::Keep
         },
         Hook::Delete => {
            // `payload.message()` is only for MESSAGE_CREATE and MESSAGE_UPDATE.
            let deleted = payload.json();
            let Some(id) = deleted.get("id").and_then(|id| id.unsigned()) else {
               return Verdict::Keep;
            };
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            let channel = deleted.get("channel_id").and_then(|id| id.unsigned());
            let guild = deleted.get("guild_id").and_then(|id| id.unsigned());
            if mark_deleted(id, channel, guild) {
               save();
            }
            if is_deleted(id) {
               Verdict::Drop
            } else {
               Verdict::Keep
            }
         },
         Hook::Bulk => {
            let bulk = payload.json();
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            let ids = bulk
               .get("ids")
               .map(|ids| ids.items())
               .unwrap_or_default()
               .iter()
               .filter_map(|id| id.unsigned())
               .collect::<Vec<_>>();
            let channel = bulk.get("channel_id").and_then(|id| id.unsigned());
            let guild = bulk.get("guild_id").and_then(|id| id.unsigned());
            let mut remaining = Vec::new();
            let mut marked = 0;
            for id in ids {
               if mark_deleted(id, channel, guild) {
                  marked += 1;
               } else {
                  remaining.push(id);
               }
            }
            if marked > 0 {
               save();
            }
            if remaining.is_empty() {
               return Verdict::Drop;
            }
            if marked > 0 {
               bulk.set("ids", &remaining.to_json());
               let _ = set_raw_json(payload, &bulk.to_text());
            }
            Verdict::Keep
         },
         _ => Verdict::Keep,
      }
   }

   async fn gateway_event(tag: Hook, _payload: &Payload) {
      if tag == Hook::Ready {
         read_account();
      }
   }

   fn render_styled(tag: Hook, id: Snowflake) -> Option<StyledRendered> {
      bind(current_user());
      let entry = STATE.with_borrow(|state| state.seen.get(&id).cloned())?;
      let options = Options::load();
      let marked =
         entry.deleted_at.is_some() && !STATE.with_borrow(|state| state.plain.contains(&id));
      // Phones draw no row background, so they keep red text.
      let overlay = options.delete_style == DeleteStyle::Overlay && is_desktop();
      match tag {
         Hook::History => {
            if !options.keep_edits || entry.changes.is_empty() {
               return None;
            }
            Some(StyledRendered {
               pieces:     history_pieces(&entry, marked && !overlay),
               text_color: None,
               background: None,
            })
         },
         Hook::Deleted => {
            let at = entry.deleted_at?;
            if !marked {
               return None;
            }
            Some(StyledRendered {
               pieces:     vec![styled(format!("Deleted · {}", clock(at)), Some(RED))],
               text_color: (!overlay).then_some(RED),
               background: overlay.then_some(OVERLAY),
            })
         },
         _ => None,
      }
   }

   /// For loaders without styled decorations: the same lines as plain text.
   fn render(tag: Hook, id: Snowflake) -> Option<Rendered> {
      // These read one piece per id or label, so they skip the styled lines.
      match tag {
         Hook::Collapse => return collapse_pieces(id),
         Hook::GrayMedia | Hook::GrayFiles => {
            bind(current_user());
            let entry = STATE.with_borrow(|state| state.seen.get(&id).cloned())?;
            // Vencord grays deleted media while the highlight shows, and removed
            // attachments always.
            return if matches!(tag, Hook::GrayMedia) {
               (entry.deleted_at.is_some()
                  && !STATE.with_borrow(|state| state.plain.contains(&id)))
               .then(|| gray(vec![id]))
            } else {
               (!entry.readded.is_empty()).then(|| gray(entry.readded))
            };
         },
         _ => {},
      }
      let styled = Self::render_styled(tag, id)?;
      let color = styled.pieces.iter().find_map(|piece| piece.color);
      Some(Rendered {
         pieces: vec![Piece {
            text: styled.pieces.into_iter().map(|piece| piece.text).collect(),
            color,
            icons: Vec::new(),
         }],
         tint:   styled.text_color.or(styled.background.map(|_| RED)),
      })
   }

   async fn discord_rewrite_response(
      tag: Hook,
      request: DiscordRequest,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      match tag {
         Hook::MessagesGet => {
            if !(200..300).contains(&status) {
               return None;
            }
            let text = body.text()?;
            let list = Value::parse(&text)?;
            if list.kind() != sunbird::plugin::json::Kind::Array {
               return None;
            }
            let items = list.items();
            let page_len = items.len();
            let mut page = Vec::new();
            for item in items {
               let Some(id) = item.get("id").and_then(|id| id.unsigned()) else {
                  continue;
               };
               let Some(content) = item.get("content").and_then(|content| content.text()) else {
                  continue;
               };
               let _ = (id, content);
               page.push(item);
               let Some(message) = body
                  .messages()
                  .into_iter()
                  .find(|message| message.id() == Some(id))
               else {
                  continue;
               };
               if logged(&message) && !STATE.with_borrow(|state| state.seen.contains_key(&id)) {
                  remember(&message);
               }
            }
            if page.len() != page_len {
               return None;
            }
            let channel_id = request.channel.or_else(|| {
               request
                  .path
                  .split('?')
                  .next()
                  .and_then(|path| path.split('/').nth(2))
                  .and_then(|text| text.parse::<u64>().ok())
            })?;
            let kept = deleted_in(channel_id, &page, &query_pairs(&request));
            let mut filled = false;
            STATE.with_borrow_mut(|state| {
               for item in page.iter().chain(&kept) {
                  if let Some(id) = item.get("id").and_then(|id| id.unsigned()) {
                     state.note(channel_id, id);
                  }
               }
            });
            for item in page.iter().chain(&kept) {
               filled |= fill_reply(item);
            }
            refold();
            if kept.is_empty() && !filled {
               return None;
            }
            let mut merged = page;
            merged.extend(kept);
            merged.sort_by(newest_first);
            Some(Response {
               status,
               body: merged.to_json(),
            })
         },
         Hook::DeleteConfirm => {
            if !(200..300).contains(&status) || !Options::load().keep_deleted {
               return None;
            }
            let path = request.path.split('?').next().unwrap_or("");
            let parts = path.split('/').collect::<Vec<_>>();
            let channel_id = parts.get(2).and_then(|text| text.parse::<u64>().ok())?;
            let message_id = parts.get(4).and_then(|text| text.parse::<u64>().ok())?;
            if parts.len() != 5 {
               return None;
            }
            let message = STATE.with_borrow(|state| state.seen.get(&message_id).cloned())?;
            if message.channel != Some(channel_id) {
               return None;
            }
            // The gateway's MESSAGE_DELETE often lands first and marks it.
            if mark_deleted(message_id, Some(channel_id), message.guild) {
               save();
            } else if !is_deleted(message_id) {
               return None;
            }
            // Phoenix drops the message when it reads this 204, after the
            // handler returns, so the copy goes back once it has.
            defer(Hook::Restore.into(), message_id);
            None
         },
         _ => None,
      }
   }

   fn action_visible(tag: Hook, message: &Message) -> bool {
      let Some(id) = message.id() else {
         return false;
      };
      STATE.with_borrow(|state| {
         state.seen.get(&id).is_some_and(|entry| {
            match tag {
               Hook::Clear | Hook::HoverClear => has_history(entry),
               Hook::Highlight | Hook::HoverOnly | Hook::SkipEdit => entry.deleted_at.is_some(),
               Hook::Edited => entry.changes.iter().any(|change| !change.removed),
               _ => false,
            }
         })
      })
   }

   fn hidden_message_items(tag: Hook, message: &Message) -> Vec<String> {
      /// Vencord's rows that do nothing on a deleted message.
      const USELESS: [MessageItem; 10] = [
         MessageItem::Edit,
         MessageItem::Reply,
         MessageItem::Forward,
         MessageItem::Thread,
         MessageItem::Pin,
         MessageItem::Delete,
         MessageItem::MarkUnread,
         MessageItem::Apps,
         MessageItem::Bookmark,
         MessageItem::Reminder,
      ];
      let deleted = tag == Hook::Items
         && message.id().is_some_and(|id| {
            STATE.with_borrow(|state| {
               state
                  .seen
                  .get(&id)
                  .is_some_and(|entry| entry.deleted_at.is_some())
            })
         });
      if !deleted {
         return Vec::new();
      }
      USELESS.iter().map(|item| item.name().to_owned()).collect()
   }

   async fn message_action(tag: Hook, _child: Option<u32>, message: &Message) {
      let Some(id) = message.id() else {
         return;
      };
      match tag {
         Hook::Clear | Hook::HoverClear => clear_history(id, message),
         Hook::Highlight => {
            STATE.with_borrow_mut(|state| {
               if !state.plain.remove(&id) {
                  state.plain.insert(id);
               }
            });
            invalidate(id);
         },
         Hook::Edited => {
            if let Err(err) = open_history(id, message) {
               write(Level::Warn, &format!("edit history: {err}"));
            }
         },
         _ => {},
      }
   }

   fn chat_action_visible(tag: Hook, chat: Chat) -> bool {
      tag == Hook::ClearChat && chat_channel(chat).is_some_and(chat_has_history)
   }

   async fn chat_action(tag: Hook, chat: Chat) {
      if tag == Hook::ClearChat
         && let Some(channel) = chat_channel(chat)
      {
         clear_chat(channel);
      }
   }

   async fn ui_event(
      tag: Hook,
      event: exports::sunbird::plugin::ui_handler::Event,
      _place: sunbird::plugin::types::Place,
   ) {
      if tag == Hook::HistoryPage
         && matches!(
            event,
            exports::sunbird::plugin::ui_handler::Event::Dismissed
         )
      {
         PAGE.set(None);
      }
   }

   async fn deferred(tag: Hook, id: u64) {
      match tag {
         Hook::Parent => {
            look_up_parent(id).await;
            return;
         },
         Hook::Dm => {
            look_up_dm(id).await;
            return;
         },
         _ => {},
      }
      if !matches!(tag, Hook::Restore) {
         return;
      }
      sleep(RESTORE_DELAY_MS).await;
      let Some(restored) = STATE
         .with_borrow(|state| state.seen.get(&id)?.message.clone())
         .and_then(|message| sunbird::plugin::json::Value::parse(&message))
      else {
         return;
      };
      restored.set("nonce", "null");
      fill_reply(&restored);
      let _ = enqueue(Event::MessageCreate.name(), &restored.to_text());
   }

   async fn setting_changed(key: OptionsKey, _settings: Options) {
      match key {
         OptionsKey::KeepAcrossRestarts => {
            if Options::load().keep_across_restarts {
               save();
            } else {
               erase();
            }
         },
         OptionsKey::DaysToKeep => save(),
         OptionsKey::DeleteStyle => {
            for decorator in [&HISTORY, &DELETED] {
               decorator.with_borrow(|decorator| {
                  if let Some(decorator) = decorator.as_ref() {
                     decorator.invalidate(None);
                  }
               });
            }
         },
         OptionsKey::CollapseDeleted => set_collapse(Options::load().collapse_deleted),
         _ => {},
      }
   }

   async fn setting_pressed(key: String) {
      if key == "clearSaved" {
         clear_saved();
      }
   }
}

fn define_settings() {
   let options = Options::load();
   let _ = options;
   sunbird::plugin::settings::define(&[
      Spec {
         key:         "keepDeleted".to_owned(),
         title:       "Keep deleted messages".to_owned(),
         description: Some("Keep deleted messages, in red".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "deleteStyle".to_owned(),
         title:       "Deleted message style".to_owned(),
         description: Some(
            "How deleted messages are marked. Phones draw no overlay and use red text".to_owned(),
         ),
         kind:        Kind::Select(Select {
            options: vec![
               SelectChoice {
                  value: "text".to_owned(),
                  label: "Red text".to_owned(),
               },
               SelectChoice {
                  value: "overlay".to_owned(),
                  label: "Red overlay".to_owned(),
               },
            ],
            default: "text".to_owned(),
         }),
      },
      Spec {
         key:         "collapseDeleted".to_owned(),
         title:       "Collapse deleted messages".to_owned(),
         description: Some(
            "Fold runs of deleted messages into one row that opens on click, like blocked \
             messages. Desktop only"
               .to_owned(),
         ),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "logEdits".to_owned(),
         title:       "Log edits".to_owned(),
         description: Some("Record earlier versions of edited messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepEdits".to_owned(),
         title:       "Show edits inline".to_owned(),
         description: Some("Show earlier versions under edited messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepAttachments".to_owned(),
         title:       "Keep removed attachments".to_owned(),
         description: Some("Leave attachments an edit took off the message in place".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreBots".to_owned(),
         title:       "Ignore bots".to_owned(),
         description: Some("Skip messages sent by bots".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreSelf".to_owned(),
         title:       "Ignore yourself".to_owned(),
         description: Some("Skip your own messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreUsers".to_owned(),
         title:       "Ignored users".to_owned(),
         description: Some("User IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreChannels".to_owned(),
         title:       "Ignored channels".to_owned(),
         description: Some(
            "Channel IDs separated by commas or spaces. A category or forum also covers the \
             channels and threads directly under it"
               .to_owned(),
         ),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreGuilds".to_owned(),
         title:       "Ignored servers".to_owned(),
         description: Some("Server IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "keepAcrossRestarts".to_owned(),
         title:       "Keep history across restarts".to_owned(),
         description: Some(
            "Save deleted messages and edit history on this device. Turning it off erases what \
             was saved"
               .to_owned(),
         ),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "daysToKeep".to_owned(),
         title:       "Days to keep saved history".to_owned(),
         description: Some("0 keeps it until newer history pushes it out".to_owned()),
         kind:        Kind::Number(30.0),
      },
      Spec {
         key:         "clearSaved".to_owned(),
         title:       "Clear saved history".to_owned(),
         description: None,
         kind:        Kind::Button(None),
      },
   ]);
}

