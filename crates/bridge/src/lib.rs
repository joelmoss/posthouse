//! The bridge from the engine to Swift: every UniFFI export, over
//! `posthouse-engine`'s own Rust API (docs/engine.md, "The Swift bridge").
//!
//! **Async.** UniFFI polls a Rust future from Swift's side, on no tokio
//! runtime. Every async call here goes straight to an engine call that
//! already runs where tokio is: `body`, `part`, `set_flag`, `change_labels`,
//! `create_label`, `rename_label`, `delete_label`, `write_draft`, `save_draft`,
//! `open_draft`, `begin_reply`, `begin_forward`, `trash_draft`, `discard_draft`,
//! `finish_saves`, `attach_file`, `remove_file`, `restore_file`,
//! `forget_removed_files`, `forget_dropped_actions`, `sign_out` and `Auth`'s calls spawn their work
//! onto the engine's own runtime and await its `JoinHandle`, which any executor
//! can poll, and `stop` only sets a flag and awaits a channel. So the bridge needs neither UniFFI's
//! tokio feature nor a runtime of its own, and it must never call tokio itself.

mod callbacks;
mod records;

use std::path::Path;
use std::sync::Arc;

use posthouse_engine::auth as engine_auth;
use posthouse_engine::engine as eng;
use posthouse_engine::engine::AttachmentId;
use posthouse_engine::lost_changes as engine_lost;
use posthouse_engine::store::{self as engine_store, Store};
use uuid::Uuid;

pub use callbacks::{EngineLogger, Observer, TokenSaveError, TokenStore};
pub use records::*;

uniffi::setup_scaffolding!();

/// What two Labels' names share when they differ only in case, as the server compares them.
#[uniffi::export]
pub fn label_name_key(name: String) -> String {
    posthouse_protocol::label_name_key(&name)
}

/// What went with a store in `data_dir` since the last sign-in, or `None` if nothing did. The
/// engine keeps it as it deletes the store.
#[uniffi::export]
pub fn lost_changes(data_dir: String) -> Option<LostChanges> {
    engine_lost::read(Path::new(&data_dir)).map(Into::into)
}

/// Keeps what the app knows was lost, in place of what is kept.
#[uniffi::export]
pub fn keep_lost_changes(data_dir: String, lost: LostChanges) -> Result<(), EngineError> {
    let LostChanges { count } = lost;
    engine_lost::keep(Path::new(&data_dir), engine_lost::LostChanges { count }).map_err(io_bug)
}

/// Forgets what was lost: someone has signed in again, or knew already.
#[uniffi::export]
pub fn forget_lost_changes(data_dir: String) -> Result<(), EngineError> {
    engine_lost::forget(Path::new(&data_dir)).map_err(io_bug)
}

/// An I/O error without its path.
fn io_bug(error: std::io::Error) -> EngineError {
    EngineError::Bug {
        reason: format!("{:?}", error.kind()),
    }
}

/// Signs in, before there is an engine. Keeps nothing on disk.
#[derive(uniffi::Object)]
pub struct Auth {
    inner: engine_auth::Auth,
}

#[uniffi::export]
impl Auth {
    #[uniffi::constructor]
    pub fn new(server_url: String, app: AppVersion) -> Result<Arc<Auth>, EngineError> {
        let inner = engine_auth::Auth::new(&server_url, app.into())?;
        Ok(Arc::new(Auth { inner }))
    }

    /// The WebAuthn options the system's passkey sheet needs.
    pub async fn passkey_begin(&self) -> Result<PasskeyOptions, EngineError> {
        Ok(self.inner.passkey_begin().await?.into())
    }

    /// Signs in with the assertion the passkey sheet returned for the last
    /// `passkey_begin`.
    pub async fn passkey_finish(
        &self,
        assertion: Assertion,
        device: NewDevice,
    ) -> Result<TokenPair, EngineError> {
        let pair = self
            .inner
            .passkey_finish(assertion.into(), device.into())
            .await?;
        Ok(pair.into())
    }

    /// Signs in with a Sign-in address and password.
    pub async fn sign_in_password(
        &self,
        sign_in_address: String,
        password: String,
        device: NewDevice,
    ) -> Result<TokenPair, EngineError> {
        let pair = self
            .inner
            .sign_in_password(sign_in_address, password, device.into())
            .await?;
        Ok(pair.into())
    }

    /// Whose store `data_dir` holds, for the User `tokens` has just signed
    /// in. Call it before keeping the tokens and opening an engine. A store
    /// from a newer engine fails with `StoreTooNew`.
    pub async fn kept_store(
        &self,
        data_dir: String,
        tokens: TokenPair,
    ) -> Result<KeptStore, EngineError> {
        let kept = self
            .inner
            .kept_store(data_dir.as_ref(), &tokens.into())
            .await?;
        Ok(kept.into())
    }

    /// Signs out a Device that signed in but never opened an engine. It
    /// touches no store.
    pub async fn sign_out(&self, tokens: TokenPair) -> Result<(), EngineError> {
        Ok(self.inner.sign_out(&tokens.into()).await?)
    }
}

/// The engine an app opens once signed in. The app reads through it too.
#[derive(uniffi::Object)]
pub struct Engine {
    inner: eng::Engine,
}

#[uniffi::export]
impl Engine {
    /// Opens the store in `config.data_dir`, signed in with `tokens`.
    /// Nothing is sent until `start()`. A store from a newer engine fails
    /// with `StoreTooNew`, and is left as it was.
    #[uniffi::constructor]
    pub fn open(
        config: EngineConfig,
        tokens: TokenPair,
        token_store: Arc<dyn TokenStore>,
        observer: Arc<dyn Observer>,
        logger: Arc<dyn EngineLogger>,
    ) -> Result<Arc<Engine>, EngineError> {
        let inner = eng::Engine::open(
            config.into(),
            tokens.into(),
            callbacks::token_store(token_store),
            callbacks::observer(observer),
            callbacks::logger(logger),
        )?;
        Ok(Arc::new(Engine { inner }))
    }

    /// Starts the sync loop and opens the live connection.
    pub fn start(&self) {
        self.inner.start();
    }

    /// Stops the sync loop and the live connection, and returns once both
    /// have.
    pub async fn stop(&self) {
        self.inner.stop().await;
    }

    /// Gives the saves of drafts still waiting up to three seconds to reach the server, for an app
    /// that is quitting, before `stop`. Returns at once if the server can't be reached.
    pub async fn finish_saves(&self) {
        self.inner.finish_saves().await;
    }

    /// Syncs every Mailbox now, cutting short any wait.
    pub fn sync_now(&self) {
        self.inner.sync_now();
    }

    /// The network came back or changed: syncs now.
    pub fn network_changed(&self) {
        self.inner.network_changed();
    }

    /// The Mac woke from sleep: the sync loop's wait for a retry keeps to
    /// the `retry_at` in the status, retrying at once when that passed
    /// while asleep. The live connection's wait to reconnect and the hold
    /// on body downloads keep to the wall clock the same way, and an open
    /// live socket must answer a ping within 10 seconds or reconnects.
    pub fn woke(&self) {
        self.inner.woke();
    }

    /// Fetches the Mailboxes again, then syncs every one.
    pub fn refresh_mailboxes(&self) {
        self.inner.refresh_mailboxes();
    }

    /// Signs the Device out, deletes the data directory and calls
    /// `signed_out`. Fails with `Offline`, keeping everything, when the
    /// server can't be reached.
    pub async fn sign_out(&self) -> Result<(), EngineError> {
        Ok(self.inner.sign_out().await?)
    }

    /// Every Mailbox in the store.
    pub fn mailboxes(&self) -> Result<Vec<Mailbox>, EngineError> {
        let mailboxes = self.store()?.mailboxes()?;
        Ok(mailboxes.into_iter().map(Into::into).collect())
    }

    /// Whether the Mailbox's first sync has finished, so its Views hold all
    /// its mail. False for a Mailbox the store doesn't hold.
    pub fn first_sync_done(&self, mailbox_id: Uuid) -> Result<bool, EngineError> {
        Ok(self.store()?.synced_version(mailbox_id)?.is_some())
    }

    /// The Mailbox's Labels, by name, as they are with what has been done to them here.
    pub fn labels(&self, mailbox_id: Uuid) -> Result<Vec<MailLabel>, EngineError> {
        let labels = self.store()?.labels(mailbox_id)?;
        Ok(labels.into_iter().map(Into::into).collect())
    }

    /// Why a new Label can't be called this, or `renaming` can't, or `None` if it can.
    pub fn label_refusal(
        &self,
        mailbox_id: Uuid,
        name: String,
        renaming: Option<Uuid>,
    ) -> Result<Option<LabelRefusal>, EngineError> {
        let refusal = self.store()?.label_refusal(mailbox_id, &name, renaming)?;
        Ok(refusal.map(Into::into))
    }

    /// The IDs of the Labels whose Views list the Thread: those of its Messages, but only Trash for
    /// one in Trash.
    pub fn thread_labels(
        &self,
        mailbox_id: Uuid,
        thread_id: Uuid,
    ) -> Result<Vec<Uuid>, EngineError> {
        Ok(self.store()?.thread_labels(mailbox_id, thread_id)?)
    }

    /// The newest of the Thread's Messages that put it in the View, or `None` when the View doesn't
    /// hold it.
    pub fn listed_message(
        &self,
        view: MailView,
        thread_id: Uuid,
    ) -> Result<Option<Uuid>, EngineError> {
        Ok(self.store()?.listed_message(view.into(), thread_id)?)
    }

    /// The Thread the Message is in now, which marking it as Junk changes, or `None` if the store
    /// doesn't hold it.
    pub fn thread_of(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<Uuid>, EngineError> {
        Ok(self.store()?.thread_of(mailbox_id, message_id)?)
    }

    /// How many Threads the View holds.
    pub fn row_count(&self, view: MailView) -> Result<u32, EngineError> {
        Ok(self.store()?.row_count(view.into())?)
    }

    /// Where the Thread is among the View's rows, counting from 0, or `None`
    /// when the View doesn't hold it.
    pub fn thread_index(
        &self,
        view: MailView,
        thread_id: Uuid,
    ) -> Result<Option<u32>, EngineError> {
        Ok(self.store()?.thread_index(view.into(), thread_id)?)
    }

    /// Up to `limit` of the View's Threads, newest first, skipping the first
    /// `offset`.
    pub fn rows(&self, view: MailView, offset: u32, limit: u32) -> Result<Vec<Row>, EngineError> {
        let rows = self.store()?.rows(view.into(), offset, limit)?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// The Thread's Messages, those in Trash included, oldest first.
    pub fn thread(&self, mailbox_id: Uuid, thread_id: Uuid) -> Result<Vec<Message>, EngineError> {
        let (messages, sending) = self.store()?.thread_and_sending(mailbox_id, thread_id)?;
        let messages = messages.into_iter().map(|message| {
            Ok(Message {
                is_sending: sending.contains(&message.id),
                ..message.try_into()?
            })
        });
        messages.collect()
    }

    /// Sets or clears a Flag on each of these Messages that doesn't show it so
    /// already, and returns those, for an undo to put back. The change is
    /// kept, and shows in every read, before this returns, and is sent to the
    /// server once it can be reached. Calls made one after another, each
    /// awaited, are applied in that order.
    ///
    /// The server can keep a draft as another Message at any time. So `as_of` says when these were
    /// what the person meant: `outbox_position()` as they chose them, or for an undo or a redo, the
    /// `at` of the change it is of. It is then for what they are by now. With none, it is for
    /// these.
    #[uniffi::method(default(as_of = None))]
    pub async fn set_flag(
        &self,
        mailbox_id: Uuid,
        message_ids: Vec<Uuid>,
        flag: Flag,
        set: bool,
        as_of: Option<i64>,
    ) -> Result<FlagDone, EngineError> {
        let flag = flag.into();
        let done = self
            .inner
            .set_flag(mailbox_id, message_ids, flag, set, as_of.map(Into::into));
        Ok(done.await?.into())
    }

    /// Makes each change to those of its Messages that it alters, and returns what that did to
    /// them, whose opposite is an undo. It is kept, shown and sent as `set_flag`'s is, all of it or
    /// none. An undo of several changes that touch the same Messages must reverse their order too.
    /// `as_of` is as for `set_flag`.
    #[uniffi::method(default(as_of = None))]
    pub async fn change_labels(
        &self,
        mailbox_id: Uuid,
        changes: Vec<LabelChange>,
        as_of: Option<i64>,
    ) -> Result<LabelsDone, EngineError> {
        let changes = changes.into_iter().map(Into::into).collect();
        let done = self
            .inner
            .change_labels(mailbox_id, changes, as_of.map(Into::into));
        Ok(done.await?.into())
    }

    /// Deletes Messages for good, once the person has agreed to that, and returns those it deleted.
    /// Any that has left Trash since they were asked stays, as does a draft that says something
    /// else. It is kept, shown and sent as `set_flag`'s is, and can't be undone. `writing` is what
    /// the drafts open in a window are called: what those say stays there, to be gone on with.
    pub async fn delete_forever(
        &self,
        mailbox_id: Uuid,
        messages: Vec<UnwantedMessage>,
        writing: Vec<Uuid>,
    ) -> Result<Vec<Uuid>, EngineError> {
        let messages = messages.into_iter().map(Into::into).collect();
        let deleted = self.inner.delete_forever(mailbox_id, messages, writing);
        Ok(deleted.await?)
    }

    /// Deletes a draft for good that was begun here, whose window is closing with nothing in it, as
    /// if it had never been begun. A save the server hasn't heard of is withdrawn. What the server
    /// has goes only if it is still what was last saved here.
    pub async fn delete_emptied_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
    ) -> Result<(), EngineError> {
        Ok(self.inner.delete_emptied_draft(mailbox_id, id).await?)
    }

    /// Where the outbox stands, for `as_of` in a change that the person chooses now, and that is
    /// made after those before it.
    pub fn outbox_position(&self) -> Result<i64, EngineError> {
        Ok(self.store()?.outbox_position()?.into())
    }

    /// What these Messages are by now, which the change that returned `at` was for: an undo of it
    /// is for those. One differs once the server has kept a draft among them as another. A draft
    /// that was moved or labelled then, and has another Device's text by now, isn't among them.
    pub fn messages_now(
        &self,
        mailbox_id: Uuid,
        message_ids: Vec<Uuid>,
        at: i64,
    ) -> Result<Vec<Uuid>, EngineError> {
        Ok(self
            .store()?
            .messages_now(mailbox_id, &message_ids, at.into())?)
    }

    /// Makes a Label, and returns its ID, which can be put on mail at once. Fails with
    /// `LabelRefused` if it can't have the name. It is kept, shown and sent as `set_flag`'s is.
    pub async fn create_label(&self, mailbox_id: Uuid, name: String) -> Result<Uuid, EngineError> {
        Ok(self.inner.create_label(mailbox_id, name).await?)
    }

    /// Renames a Label and each nested under it, all or none. Fails with `LabelRefused` if one of
    /// them can't have its new name.
    pub async fn rename_label(
        &self,
        mailbox_id: Uuid,
        label_id: Uuid,
        name: String,
    ) -> Result<(), EngineError> {
        Ok(self.inner.rename_label(mailbox_id, label_id, name).await?)
    }

    /// Deletes a Label, which takes it off every Message and deletes none. Those nested under it
    /// stay.
    pub async fn delete_label(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.delete_label(mailbox_id, label_id).await?)
    }

    /// Keeps what has been typed into a draft, here alone, before it returns. The app chooses `id`
    /// for a new one, and calls it that from then on. One with nothing in it isn't begun.
    pub async fn write_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        content: DraftContent,
    ) -> Result<(), EngineError> {
        Ok(self
            .inner
            .write_draft(mailbox_id, id, content.into())
            .await?)
    }

    /// Queues a save of what has been typed into the draft since the last one, if anything, to be
    /// sent to the server once it can be reached. Fails with `DraftTooLarge` if the server wouldn't
    /// take it, and then it stays here.
    pub async fn save_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.save_draft(mailbox_id, id).await?)
    }

    /// Sends a draft, with what was last typed into it. Once this returns it is certain to go, or
    /// to be told of in `dropped_actions` with its text kept, whatever becomes of the app or the
    /// network. It shows as waiting to be sent until the server has taken it, and what is typed
    /// into it from now on is a new draft. Asked again for the same text, it does nothing.
    ///
    /// Fails with `SendRefused` if it can't be sent as it is, and then nothing has changed. For
    /// `AlreadySent`, ask the person, and call `send_draft_again` if they say yes.
    pub async fn send_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.send_draft(mailbox_id, id).await?)
    }

    /// `send_draft`, once the person has agreed that a message that went already goes a second
    /// time.
    pub async fn send_draft_again(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.send_draft_again(mailbox_id, id).await?)
    }

    /// Why this can't be sent to those it names, if it can't, before anything is asked of the
    /// person or kept. `send_draft` asks the same again.
    pub fn send_refusal(&self, content: DraftContent) -> Option<SendRefusal> {
        engine_store::send_refusal(&content.into()).map(Into::into)
    }

    /// Opens a draft of this Mailbox to go on writing it, downloading it first if it isn't here.
    /// A reply or a forward comes with its quote. Fails with `DraftNotPlain` if it holds more than
    /// plain text, files and what it quotes, and with `DraftSending` if it waits to be sent.
    pub async fn open_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<OpenDraft, EngineError> {
        Ok(self.inner.open_draft(mailbox_id, message_id).await?.into())
    }

    /// Begins a reply to a Message, with the original under it. The app chooses `id` for it, as for
    /// `write_draft`. `utc_offset` is this Mac's at the original's date, in seconds, for the line
    /// that says when that was written. The original and its own pictures are downloaded first if
    /// they aren't here.
    ///
    /// Nothing is kept as a draft until something in it changes, a file is attached or it is sent.
    /// Fails with `Offline`, with `NotFound` if the original is gone, in Trash or a draft, or with
    /// `Cancelled` once `cancel_beginning` is called for it.
    pub async fn begin_reply(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        to: ReplyTo,
        utc_offset: i32,
    ) -> Result<OpenDraft, EngineError> {
        let begun = self
            .inner
            .begin_reply(mailbox_id, id, message_id, to.into(), utc_offset);
        Ok(begun.await?.into())
    }

    /// Begins to forward a Message, as `begin_reply` does a reply, with the original quoted and its
    /// files attached. It is to nobody yet, and answers nothing.
    ///
    /// Files that aren't here are downloaded first. That goes on after a lost connection, and
    /// `beginnings` says how it gets on. If the message would be too large to send with all of them,
    /// or they are very many, `left_out` in the draft names those that didn't come along, for the
    /// person to be told. Fails with `DiskFull` too.
    pub async fn begin_forward(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        utc_offset: i32,
    ) -> Result<OpenDraft, EngineError> {
        let begun = self
            .inner
            .begin_forward(mailbox_id, id, message_id, utc_offset);
        Ok(begun.await?.into())
    }

    /// Gives up on a reply or a forward that has yet to begin, by the `id` the app chose for it. What
    /// has been downloaded is kept, so asking for it again goes on from there.
    pub fn cancel_beginning(&self, id: Uuid) {
        self.inner.cancel_beginning(id);
    }

    /// The replies and forwards that wait for files of the original, and how far those are.
    /// `downloads_changed` says when to ask again.
    pub fn beginnings(&self) -> Vec<BeginningDownload> {
        self.inner
            .beginnings()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// Whether a reply to everyone would reach anyone that a reply to the sender doesn't.
    pub fn can_reply_to_everyone(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<bool, EngineError> {
        Ok(self
            .store()?
            .can_reply_to_everyone(mailbox_id, message_id)?)
    }

    /// Moves a draft being written to Trash, with what was last typed into it, and returns what
    /// that did, as `change_labels` does. Its Message can change at any time, so only this is sure
    /// to move this draft, and not what another Device made of it.
    ///
    /// `giving_up` is what the draft says and has, if that is too large to save and the person has
    /// agreed to lose it. It is forgotten with the move. If nothing moves, or the draft says
    /// anything else by now, the text stays.
    #[uniffi::method(default(giving_up = None))]
    pub async fn trash_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        giving_up: Option<GivenUp>,
    ) -> Result<LabelsDone, EngineError> {
        let giving_up = giving_up.map(Into::into);
        Ok(self
            .inner
            .trash_draft(mailbox_id, id, giving_up)
            .await?
            .into())
    }

    /// Attaches a file to a draft, after those it has, and begins the draft if there is none. What
    /// the file holds is copied and on the disk before this returns, so it outlasts the app and the
    /// file it came from. It is saved to the server with the rest of the draft.
    ///
    /// Fails with `FileRefused`, and changes nothing, if the message would be larger than the
    /// server takes, or the file can't be read or kept.
    pub async fn attach_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        name: String,
        content_type: String,
        source: FileSource,
    ) -> Result<AttachedFile, EngineError> {
        let source = source.into();
        let attaching = self
            .inner
            .attach_file(mailbox_id, id, name, content_type, source);
        Ok(attaching.await?.into())
    }

    /// Takes a file out of a draft. `restore_file` puts it back, until `forget_removed_files`.
    pub async fn remove_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
    ) -> Result<(), EngineError> {
        Ok(self.inner.remove_file(mailbox_id, id, file).await?)
    }

    /// Puts back a file taken out of a draft, where it was among the others. The draft can then be
    /// too large to be saved, until something else goes. Fails with `NotFound` if it isn't here any
    /// more.
    pub async fn restore_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
    ) -> Result<(), EngineError> {
        Ok(self.inner.restore_file(mailbox_id, id, file).await?)
    }

    /// Lets go of the files taken out of a draft, as its window closes and with it the way to put
    /// them back.
    pub async fn forget_removed_files(&self, id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.forget_removed_files(id).await?)
    }

    /// Where what a file attached to this draft holds is, to be copied and never written. It is
    /// named by its hash, not as the person knows it.
    pub fn file_path(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
    ) -> Result<Option<String>, EngineError> {
        let path = self.store()?.file_path(mailbox_id, id, file)?;
        Ok(path.map(|path| path.to_string_lossy().into_owned()))
    }

    /// The large uploads under way, and those waiting to go on after a failure.
    pub fn uploads(&self) -> Vec<DraftUpload> {
        self.inner.uploads().into_iter().map(Into::into).collect()
    }

    /// Forgets what was typed into a draft, once the person has agreed to lose it. What the server
    /// has of it stays.
    pub async fn discard_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        Ok(self.inner.discard_draft(mailbox_id, id).await?)
    }

    /// What a draft being written here is called by, if this is its Message, so that a window open
    /// for it can be found.
    pub fn draft_of(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<Uuid>, EngineError> {
        Ok(self.store()?.draft_of(mailbox_id, message_id)?)
    }

    /// The drafts with text to be saved that show nowhere, as one too large for the server does, or
    /// one whose Mailbox has gone. Nobody can find them, so the app opens their windows.
    pub fn stranded_drafts(&self) -> Result<Vec<StrandedDraft>, EngineError> {
        let stranded = self.store()?.stranded_drafts()?.into_iter();
        let named = stranded.map(|(mailbox_id, draft)| StrandedDraft {
            mailbox_id,
            draft: draft.into(),
        });
        Ok(named.collect())
    }

    /// How far the draft has got, or `None` if nothing of it has been kept.
    pub fn draft_state(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
    ) -> Result<Option<DraftState>, EngineError> {
        Ok(self.store()?.draft_state(mailbox_id, id)?.map(Into::into))
    }

    /// How many changes the server hasn't answered, drafts not sent to it included: what signing
    /// out would lose.
    pub fn unsent_actions(&self) -> Result<u32, EngineError> {
        Ok(self.store()?.unsent_actions()?)
    }

    /// The Actions the outbox gave up that the person hasn't been told of,
    /// oldest first.
    pub fn dropped_actions(&self) -> Result<Vec<DroppedAction>, EngineError> {
        let dropped = self.store()?.dropped_actions()?;
        Ok(dropped.into_iter().map(Into::into).collect())
    }

    /// Forgets the dropped Actions up to `position`: the person has been told.
    pub async fn forget_dropped_actions(&self, position: i64) -> Result<(), EngineError> {
        Ok(self.inner.forget_dropped_actions(position).await?)
    }

    /// The Message's body, sanitised for the web view. Its raw message is
    /// downloaded first if it isn't cached.
    pub async fn body(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        allow_remote: bool,
    ) -> Result<Body, EngineError> {
        let body = self
            .inner
            .body(mailbox_id, message_id, allow_remote)
            .await?;
        Ok(body.into())
    }

    /// One part of the Message, such as `1.2`, from its cached raw message. Given a reply's draft in
    /// its place, it is a picture of the quote.
    pub async fn part(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        part: String,
    ) -> Result<Part, EngineError> {
        let part = self.inner.part(mailbox_id, message_id, part).await?;
        Ok(part.into())
    }

    /// Copies what an attachment of a Message holds to `to`, where there must be nothing yet, for
    /// the app to do with as it likes. `part` is from the Message's `attachments`, and `raw` is the
    /// Message's as it had those: a draft that has been saved again fails with `NotFound`, since its
    /// parts are numbered anew.
    ///
    /// If it isn't on this Device it is downloaded first, which goes on after a lost connection.
    /// `downloads_changed` says how that gets on. Fails with `Offline`, with `NotFound` if the
    /// Message or the attachment has gone, with `DiskFull`, and with `Cancelled` once
    /// `cancel_attachment` is called for it.
    pub async fn copy_attachment(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: String,
        part: String,
        to: String,
    ) -> Result<(), EngineError> {
        let id = AttachmentId {
            mailbox_id,
            message_id,
            raw,
            part,
        };
        Ok(self.inner.copy_attachment(id, to.into()).await?)
    }

    /// Stops the download of an attachment, for everyone waiting for it. What has come is kept, so
    /// the next one goes on from there.
    pub fn cancel_attachment(&self, mailbox_id: Uuid, message_id: Uuid, raw: String, part: String) {
        self.inner.cancel_attachment(&AttachmentId {
            mailbox_id,
            message_id,
            raw,
            part,
        });
    }

    /// The downloads of attachments under way.
    pub fn attachment_downloads(&self) -> Vec<AttachmentDownload> {
        let downloads = self.inner.attachment_downloads().into_iter();
        downloads.map(Into::into).collect()
    }

    /// Which attachments of a Message with this `raw` can be had without the network, by part.
    pub fn attachments_here(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: String,
    ) -> Result<Vec<String>, EngineError> {
        Ok(self.inner.attachments_here(mailbox_id, message_id, &raw)?)
    }
}

impl Engine {
    /// The store, for one read. The handle isn't kept: sign-out closes the
    /// store, and a read after it fails with `SignedOut`.
    fn store(&self) -> Result<Arc<Store>, EngineError> {
        Ok(self.inner.store()?)
    }
}
