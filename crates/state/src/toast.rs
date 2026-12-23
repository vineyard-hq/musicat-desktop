use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AnyWeakEntity, App, AppContext as _, Context, Entity, Global, SharedString, Task};

/// How long a finished toast stays that has no button and says something went as asked, or only
/// tells something: long enough to glance at.
const BRIEF_LINGER: Duration = Duration::from_secs(4);
/// How long a finished toast stays that has a button, such as Undo, Review or Retry, or says
/// something went wrong or only partly worked: long enough to read it and reach the button.
const LONG_LINGER: Duration = Duration::from_secs(10);

type Run = Rc<dyn Fn(&mut App)>;

/// What a toast reports, which picks its icon. `Loading` stays up until it is settled or
/// dismissed, since the work it reports is still going on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A plain message with no icon.
    Plain,
    Done,
    Info,
    Warning,
    Failed,
    Loading,
}

/// A page a toast leads to, which the views turn into a destination.
#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    Song(SharedString),
    Album(SharedString),
    Artist(SharedString),
    Playlist(SharedString),
    /// The music folders page of settings, where local folders are added and rescanned.
    MusicFolders,
    /// The account page of settings, where the account connected beside the Musicat account
    /// signs in.
    Account,
    /// The search page, asking for this query.
    Search(SharedString),
}

/// A button on a toast. Pressing it runs the handler, opens the target or the link if there is
/// one, and then dismisses the toast.
#[derive(Clone)]
pub struct ToastAction {
    /// The Fluent key of the button's label.
    pub key: SharedString,
    /// The page the button opens after the handler has run.
    pub target: Option<Target>,
    /// The web page the button opens in the browser after the handler has run.
    pub url: Option<SharedString>,
    /// Whether the button does nothing but open `target`, so it can be left out while that page
    /// is the one on screen.
    pub only_opens: bool,
    run: Run,
}

impl ToastAction {
    pub fn new(key: impl Into<SharedString>, run: impl Fn(&mut App) + 'static) -> Self {
        Self {
            key: key.into(),
            target: None,
            url: None,
            only_opens: false,
            run: Rc::new(run),
        }
    }

    pub fn run(&self, cx: &mut App) {
        (self.run)(cx)
    }
}

/// One toast, built with the methods below and shown with [`Toasts::post`].
#[derive(Clone)]
pub struct Toast {
    pub id: usize,
    pub outcome: Outcome,
    pub key: SharedString,
    pub name: Option<SharedString>,
    /// How many things the message is about, passed as `$count` so Fluent can pick a plural.
    pub count: Option<usize>,
    /// Further numbers the message and its note name, each passed as a Fluent variable of its
    /// own, such as `$total` in "247 of 250 songs".
    pub numbers: Vec<(&'static str, usize)>,
    /// A line of its own below the text, such as the error behind a failure. Not translated.
    pub detail: Option<SharedString>,
    /// The Fluent key of a line below the text that explains it. `detail` takes the line when
    /// both are set.
    pub note: Option<SharedString>,
    pub target: Option<Target>,
    /// The emphasised button, such as Undo.
    pub action: Option<ToastAction>,
    /// The quiet button beside the action, such as Cancel.
    pub cancel: Option<ToastAction>,
    /// How far the work a loading toast waits on has got, from 0 to 1, which shows a filling
    /// ring in place of the spinner. `None` while there is no telling.
    pub progress: Option<f32>,
    /// Whether the message keeps to one line, cut short with an ellipsis, rather than wrapping.
    pub single_line: bool,
    /// Runs when the listener dismisses the toast by its cross or a swipe. Closing it from code
    /// or letting it expire runs nothing.
    dismissed: Option<Run>,
    /// Runs when the toast's clock runs out. Closing it from code or by hand runs nothing.
    expired: Option<Run>,
    /// Whether the toast stays until dismissed even once the work it reports is over, which only
    /// a toast whose button can be reached nowhere else may ask for.
    lasting: bool,
    /// A separate local cleanup action that stays available across account switches.
    device_retry: bool,
    /// When the clock last started running.
    rest: Instant,
    /// Time the clock already ran before it was last paused.
    spent: Duration,
    /// Whether the listener holds the toast, by pointing at it or with keyboard focus on one of
    /// its buttons, which stops its clock alone.
    held: bool,
    /// Where the toast stands in the stack, the latest shown or settled in front.
    order: usize,
}

impl Toast {
    pub fn new(outcome: Outcome, key: impl Into<SharedString>) -> Self {
        Self {
            id: 0,
            outcome,
            key: key.into(),
            name: None,
            count: None,
            numbers: Vec::new(),
            detail: None,
            note: None,
            target: None,
            action: None,
            cancel: None,
            progress: None,
            dismissed: None,
            expired: None,
            single_line: false,
            device_retry: false,
            lasting: false,
            rest: Instant::now(),
            spent: Duration::ZERO,
            held: false,
            order: 0,
        }
    }

    /// The toast shown as `id` from `now`, standing at `order`, with a whole life ahead of it,
    /// as a new toast and a settled one both are.
    fn begun(self, id: usize, order: usize, now: Instant) -> Self {
        Self {
            id,
            order,
            rest: now,
            spent: Duration::ZERO,
            ..self
        }
    }

    /// Where the toast stands in the stack: the one with the highest order is in front, so a
    /// toast settled into its result comes to the front as it changes.
    pub fn order(&self) -> usize {
        self.order
    }

    /// Fills the message's `$name` and shows it in bold.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }

    /// Passes `value` to the message and its note as the Fluent variable `$name`.
    pub fn number(mut self, name: &'static str, value: usize) -> Self {
        self.numbers.push((name, value));
        self
    }

    /// Adds a second line. It goes through [`music::redact`] first, since the detail is often an
    /// error that names the url it failed on, and people share screenshots of toasts.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        let detail = detail.into();
        self.detail = Some(match music::redact(&detail) {
            Cow::Borrowed(_) => detail,
            Cow::Owned(clean) => clean.into(),
        });
        self
    }

    pub fn note(mut self, key: impl Into<SharedString>) -> Self {
        self.note = Some(key.into());
        self
    }

    /// Makes the bold name a link to the target's page.
    pub fn target(mut self, target: Option<Target>) -> Self {
        self.target = target;
        self
    }

    pub fn action(
        mut self,
        key: impl Into<SharedString>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.action = Some(ToastAction::new(key, run));
        self
    }

    pub fn cancel(
        mut self,
        key: impl Into<SharedString>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.cancel = Some(ToastAction::new(key, run));
        self
    }

    /// Adds a button that opens the target's page.
    pub fn open(mut self, key: impl Into<SharedString>, target: Target) -> Self {
        let mut action = ToastAction::new(key, |_| {});
        action.target = Some(target);
        action.only_opens = true;
        self.action = Some(action);
        self
    }

    /// Adds a quiet button beside the action that opens the target's page, such as Open
    /// playlist beside Review.
    pub fn open_beside(mut self, key: impl Into<SharedString>, target: Target) -> Self {
        let mut cancel = ToastAction::new(key, |_| {});
        cancel.target = Some(target);
        cancel.only_opens = true;
        self.cancel = Some(cancel);
        self
    }

    /// Adds a button that runs `run` and then opens the target's page.
    pub fn lead(
        mut self,
        key: impl Into<SharedString>,
        target: Target,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        let mut action = ToastAction::new(key, run);
        action.target = Some(target);
        self.action = Some(action);
        self
    }

    /// Adds a button that opens `url` in the browser.
    pub fn visit(mut self, key: impl Into<SharedString>, url: impl Into<SharedString>) -> Self {
        let mut action = ToastAction::new(key, |_| {});
        action.url = Some(url.into());
        self.action = Some(action);
        self
    }

    /// Adds an Undo button. `run` puts back what the toast reports was removed, and has to cope
    /// with everything that may have changed since, since the toast stays up for about ten
    /// seconds, unless it was made to last.
    pub fn undo(self, run: impl Fn(&mut App) + 'static) -> Self {
        self.action("common-undo", run)
    }

    /// Shows how far the work has got, from 0 to 1, as a ring that fills in place of the spinner.
    pub fn progress(mut self, done: f32) -> Self {
        self.progress = Some(done);
        self
    }

    /// Keeps the message to one line, for a toast that names something whose name may run long.
    pub fn single_line(mut self) -> Self {
        self.single_line = true;
        self
    }

    /// Runs `run` when the listener dismisses the toast, which makes the cross and a swipe
    /// undo what the toast reports, such as a download under way.
    pub fn on_dismiss(mut self, run: impl Fn(&mut App) + 'static) -> Self {
        self.dismissed = Some(Rc::new(run));
        self
    }

    /// Runs `run` when the toast's clock runs out, for work that waits out the chance to undo it.
    pub fn on_expire(mut self, run: impl Fn(&mut App) + 'static) -> Self {
        self.expired = Some(Rc::new(run));
        self
    }

    /// Keeps the toast up until the user or the code dismisses it. Only for a toast whose button
    /// the listener has to press and can reach nowhere else: a finished result closes by itself,
    /// buttons or not, and a loading toast stays until it is settled without asking.
    pub fn lasting(mut self) -> Self {
        self.lasting = true;
        self
    }

    /// Keeps a device-local cleanup retry across sign-out and separate from other batches.
    /// The callback must capture its original owner and never act on a different account.
    pub fn device_retry(mut self) -> Self {
        self.device_retry = true;
        self
    }

    /// Whether the toast is a cleanup of this device that belongs to no account, which is all a
    /// screen with nobody signed in shows.
    pub fn is_device_retry(&self) -> bool {
        self.device_retry
    }

    /// Whether the listener holds the toast, which stops its clock.
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// Whether the toast stays until the user or the code dismisses it.
    pub fn is_lasting(&self) -> bool {
        self.linger().is_none()
    }

    /// How long the toast stays while nobody holds it, or `None` while it stays until dismissed:
    /// a loading toast until it settles, and a toast made to last. A finished result stays long
    /// enough to read when it has a button or reports a failure or a warning, and briefly
    /// otherwise.
    fn linger(&self) -> Option<Duration> {
        if self.lasting || self.outcome == Outcome::Loading {
            return None;
        }
        let button = self.action.is_some() || self.cancel.is_some();
        let trouble = matches!(self.outcome, Outcome::Failed | Outcome::Warning);
        match button || trouble {
            true => Some(LONG_LINGER),
            false => Some(BRIEF_LINGER),
        }
    }

    /// How long a clock running at `now` still has to go.
    fn left_at(&self, now: Instant) -> Option<Duration> {
        let ran = self.spent + now.saturating_duration_since(self.rest);
        self.linger().map(|linger| linger.saturating_sub(ran))
    }

    /// Whether the toast can act on or lead into the account it was shown for. A loading toast
    /// counts because whatever settles it may add an Undo.
    fn bound(&self) -> bool {
        (self.action.is_some() && !self.device_retry)
            || self.cancel.is_some()
            || self.target.is_some()
            || self.outcome == Outcome::Loading
    }

    fn same(&self, other: &Self) -> bool {
        !self.device_retry
            && !other.device_retry
            && self.outcome == other.outcome
            && self.key == other.key
            && self.name == other.name
            && self.count == other.count
            && self.numbers == other.numbers
            && self.detail == other.detail
            && self.note == other.note
            && self.target == other.target
            && opens(self.action.as_ref()) == opens(other.action.as_ref())
            && opens(self.cancel.as_ref()) == opens(other.cancel.as_ref())
    }
}

/// The toasts on screen, oldest first. A toast's clock stops while the listener holds it, as
/// the stack says with [`Toasts::hold`], and every other toast's keeps running, so toasts that
/// arrive meanwhile never pile up. Time is read from gpui's executor, which tests move on.
pub struct Toasts {
    shown: Vec<Toast>,
    next: usize,
    clocks: HashMap<usize, Task<()>>,
    /// What each holder holds: a stack that draws the toasts, with the ones under its pointer or
    /// keyboard focus. A toast is held while any holder that still exists holds it.
    holds: Vec<(AnyWeakEntity, Vec<usize>)>,
}

struct Installed(Entity<Toasts>);

impl Global for Installed {}

impl Toasts {
    pub fn entity(cx: &mut App) -> Entity<Self> {
        if cx.try_global::<Installed>().is_none() {
            let toasts = cx.new(|_| Self {
                shown: Vec::new(),
                next: 0,
                clocks: HashMap::new(),
                holds: Vec::new(),
            });
            cx.set_global(Installed(toasts));
        }
        cx.global::<Installed>().0.clone()
    }

    pub fn show(outcome: Outcome, key: impl Into<SharedString>, cx: &mut App) {
        Self::post(Toast::new(outcome, key), cx);
    }

    pub fn about(
        outcome: Outcome,
        key: impl Into<SharedString>,
        name: impl Into<SharedString>,
        cx: &mut App,
    ) {
        Self::post(Toast::new(outcome, key).name(name), cx);
    }

    pub fn linked(
        outcome: Outcome,
        key: impl Into<SharedString>,
        name: impl Into<SharedString>,
        target: Option<Target>,
        cx: &mut App,
    ) {
        Self::post(Toast::new(outcome, key).name(name).target(target), cx);
    }

    /// Shows a toast with `detail` on a line below the text, and `name`, when given, as `$name`.
    pub fn with_detail(
        outcome: Outcome,
        key: impl Into<SharedString>,
        name: Option<SharedString>,
        detail: impl Into<SharedString>,
        cx: &mut App,
    ) {
        let mut toast = Toast::new(outcome, key).detail(detail);
        toast.name = name;
        Self::post(toast, cx);
    }

    /// Shows a toast and returns its id, which [`Self::settle`] and [`Self::close`] take. Every
    /// call shows a new toast, except a failure or warning that says the same thing as one
    /// already up. Those can fire again on their own, so the one up restarts its clock instead
    /// and its id is returned.
    pub fn post(toast: Toast, cx: &mut App) -> usize {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| this.push(toast, cx))
    }

    /// Replaces what toast `id` says, the way a loading toast turns into its result: it comes to
    /// the front of the stack and its clock starts over, so the result stays its whole life from
    /// the moment it changes, whatever the toast it replaces had used. Nothing happens when the
    /// toast is already gone.
    pub fn settle(id: usize, toast: Toast, cx: &mut App) {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| {
            let Some(at) = this.shown.iter().position(|shown| shown.id == id) else {
                return;
            };
            let order = this.take_turn();
            let now = cx.background_executor().now();
            // the listener still holds the toast that changed under them
            let held = this.shown[at].held;
            this.shown[at] = Toast {
                held,
                ..toast.begun(id, order, now)
            };
            this.arm(id, now, cx);
            cx.notify();
        });
    }

    /// Settles toast `id` into `toast` as [`Self::settle`] does, or shows `toast` anew when the
    /// listener dismissed `id` meanwhile, so a result is never lost with the toast that waited
    /// for it. Answers the id `toast` is shown under.
    pub fn settle_or_post(id: usize, toast: Toast, cx: &mut App) -> usize {
        let shown = Self::entity(cx)
            .read(cx)
            .shown
            .iter()
            .any(|shown| shown.id == id);
        match shown {
            true => {
                Self::settle(id, toast, cx);
                id
            }
            false => Self::post(toast, cx),
        }
    }

    /// Moves the progress toast `id` shows to `done`, from 0 to 1, leaving its clock and the rest
    /// of what it says alone. Nothing happens when the toast is already gone.
    pub fn progress(id: usize, done: f32, cx: &mut App) {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| {
            let Some(toast) = this.shown.iter_mut().find(|shown| shown.id == id) else {
                return;
            };
            if toast.progress != Some(done) {
                toast.progress = Some(done);
                cx.notify();
            }
        });
    }

    /// Dismisses toast `id` for the listener, by its cross or a swipe, then runs what the toast
    /// set with [`Toast::on_dismiss`]. It runs outside the stack's update, so it may post toasts.
    pub fn discard(id: usize, cx: &mut App) {
        let toasts = Self::entity(cx);
        let run = toasts
            .read(cx)
            .shown
            .iter()
            .find(|shown| shown.id == id)
            .and_then(|shown| shown.dismissed.clone());
        toasts.update(cx, |this, cx| this.dismiss(id, cx));
        if let Some(run) = run {
            run(cx);
        }
    }

    /// Dismisses toast `id` from outside the stack.
    pub fn close(id: usize, cx: &mut App) {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| this.dismiss(id, cx));
    }

    /// Dismisses every toast.
    pub fn clear(cx: &mut App) {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| {
            this.shown.clear();
            this.clocks.clear();
            cx.notify();
        });
    }

    /// Dismisses every toast bound to the account being signed out of. Plain messages stay, so
    /// one that explains the sign-out itself is still read.
    pub fn clear_account(cx: &mut App) {
        let toasts = Self::entity(cx);
        toasts.update(cx, |this, cx| {
            let clocks = &mut this.clocks;
            this.shown.retain(|toast| {
                let bound = toast.bound();
                if bound {
                    clocks.remove(&toast.id);
                }
                !bound
            });
            cx.notify();
        });
    }

    pub fn shown(&self) -> &[Toast] {
        &self.shown
    }

    pub fn dismiss(&mut self, id: usize, cx: &mut Context<Self>) {
        self.shown.retain(|toast| toast.id != id);
        self.clocks.remove(&id);
        cx.notify();
    }

    /// Makes `held` what `holder` holds, the toasts the listener points at or has keyboard focus
    /// in there, stopping their clocks and running that of every toast nobody holds any more. A
    /// clock run again has only the time it had left.
    ///
    /// A hold never outlives its holder. One that is gone holds nothing, whether it let go
    /// first or was dropped still holding, as a window closed into the tray drops its stack: it
    /// says so with an empty `held` as it goes, and whatever a holder that is gone still has
    /// here is let go the next time anyone holds or lets go. So no clock stays stopped with
    /// nobody left to start it.
    pub fn hold(&mut self, holder: &AnyWeakEntity, held: &[usize], cx: &mut Context<Self>) {
        self.holds
            .retain(|(by, _)| by.is_upgradable() && by.entity_id() != holder.entity_id());
        if !held.is_empty() && holder.is_upgradable() {
            self.holds.push((holder.clone(), held.to_vec()));
        }
        let holds = &self.holds;
        let now = cx.background_executor().now();
        let mut changed = Vec::new();
        for toast in &mut self.shown {
            let holds = holds.iter().any(|(_, held)| held.contains(&toast.id));
            if toast.held == holds {
                continue;
            }
            toast.held = holds;
            match holds {
                true => toast.spent += now.saturating_duration_since(toast.rest),
                false => toast.rest = now,
            }
            changed.push(toast.id);
        }
        for id in changed {
            self.arm(id, now, cx);
        }
    }

    fn push(&mut self, toast: Toast, cx: &mut Context<Self>) -> usize {
        let repeats = matches!(toast.outcome, Outcome::Failed | Outcome::Warning);
        if let Some(shown) = self
            .shown
            .iter_mut()
            .find(|shown| repeats && shown.same(&toast))
        {
            let id = shown.id;
            let now = cx.background_executor().now();
            shown.rest = now;
            shown.spent = Duration::ZERO;
            self.arm(id, now, cx);
            return id;
        }

        let id = self.take_turn();
        let now = cx.background_executor().now();
        self.shown.push(toast.begun(id, id, now));
        self.arm(id, now, cx);
        cx.notify();
        id
    }

    /// The next number for a toast's id or order, each used once.
    fn take_turn(&mut self) -> usize {
        let turn = self.next;
        self.next += 1;
        turn
    }

    /// Starts the clock that dismisses toast `id` once the time it has left at `now` runs out. A
    /// held toast and a toast that never expires get no clock.
    fn arm(&mut self, id: usize, now: Instant, cx: &mut Context<Self>) {
        self.clocks.remove(&id);
        let Some(toast) = self
            .shown
            .iter()
            .find(|toast| toast.id == id && !toast.held)
        else {
            return;
        };
        let Some(wait) = toast.left_at(now) else {
            return;
        };
        let clock = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                let expired = this
                    .shown
                    .iter()
                    .find(|toast| toast.id == id)
                    .and_then(|toast| toast.expired.clone());
                this.dismiss(id, cx);
                // outside the stack's update, so it may read or post toasts
                if let Some(run) = expired {
                    cx.defer(move |cx| run(cx));
                }
            })
            .ok();
        });
        self.clocks.insert(id, clock);
    }
}

/// Where a toast's button leads, so two toasts whose buttons open different pages never merge
/// into one that keeps only the first's.
fn opens(action: Option<&ToastAction>) -> Option<(&Option<Target>, &Option<SharedString>)> {
    action.map(|action| (&action.target, &action.url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lasting_retries_for_distinct_batches_do_not_coalesce() {
        let retry = || {
            Toast::new(Outcome::Failed, "toast-local-delete-cleanup-failed")
                .count(1)
                .action("trouble-retry", |_| {})
                .device_retry()
                .lasting()
        };
        assert!(retry().is_lasting());
        assert!(!retry().same(&retry()));
        assert!(!retry().bound());
        assert!(
            Toast::new(Outcome::Failed, "failure")
                .action("trouble-retry", |_| {})
                .bound()
        );
    }

    #[test]
    fn a_finished_toast_stays_long_with_a_button_or_bad_news_and_briefly_otherwise() {
        let skipped = Toast::new(Outcome::Info, "toast-import-review-skipped").undo(|_| {});
        assert_eq!(skipped.linger(), Some(LONG_LINGER));
        let target = Target::Playlist("playlist".into());
        let review = Toast::new(Outcome::Done, "toast-import-done")
            .open_beside("toast-open-playlist", target.clone())
            .lead("toast-import-review", target, |_| {});
        assert_eq!(review.linger(), Some(LONG_LINGER));
        assert!(!review.is_lasting());
        // a failure or a warning is read, button or not
        for outcome in [Outcome::Failed, Outcome::Warning] {
            assert_eq!(Toast::new(outcome, "bad").linger(), Some(LONG_LINGER));
        }
        // what went as asked, or only tells something, is glanced at
        for outcome in [Outcome::Plain, Outcome::Done, Outcome::Info] {
            assert_eq!(Toast::new(outcome, "fine").linger(), Some(BRIEF_LINGER));
        }
        // a loading toast stays until it settles, whatever buttons it has
        let loading = Toast::new(Outcome::Loading, "toast-import-started").cancel("stop", |_| {});
        assert_eq!(loading.linger(), None);
        // and a toast made to last stays whichever way round it was built
        let kept = Toast::new(Outcome::Info, "kept").lasting().undo(|_| {});
        assert_eq!(kept.linger(), None);
        let kept = Toast::new(Outcome::Info, "kept").undo(|_| {}).lasting();
        assert_eq!(kept.linger(), None);
    }

    /// Whether toast `id` is still on screen.
    fn up(id: usize, cx: &mut gpui::TestAppContext) -> bool {
        cx.update(|cx| {
            Toasts::entity(cx)
                .read(cx)
                .shown()
                .iter()
                .any(|toast| toast.id == id)
        })
    }

    /// Moves the test clock, which the toasts read their time from, on by `by` and runs whatever
    /// came due.
    fn wait(by: Duration, cx: &mut gpui::TestAppContext) {
        cx.executor().advance_clock(by);
        cx.run_until_parked();
    }

    /// Holds exactly the toasts in `held`.
    fn hold(held: &[usize], cx: &mut gpui::TestAppContext) {
        let hand = cx.update(|cx| {
            if !cx.has_global::<Hand>() {
                let hand = cx.new(|_| ());
                cx.set_global(Hand(hand));
            }
            AnyWeakEntity::from(cx.global::<Hand>().0.downgrade())
        });
        hold_as(&hand, held, cx);
    }

    /// The one holder most of these tests hold toasts with, standing in for the stack.
    struct Hand(Entity<()>);

    impl Global for Hand {}

    /// Makes `held` what `holder` holds.
    fn hold_as(holder: &AnyWeakEntity, held: &[usize], cx: &mut gpui::TestAppContext) {
        let toasts = cx.update(Toasts::entity);
        toasts.update(cx, |toasts, cx| toasts.hold(holder, held, cx));
    }

    /// A holder of its own, as a stack is, with the handle the toasts know it by.
    fn holder(cx: &mut gpui::TestAppContext) -> (Entity<()>, AnyWeakEntity) {
        let stack = cx.new(|_| ());
        let weak = AnyWeakEntity::from(stack.downgrade());
        (stack, weak)
    }

    /// Whether toast `id` is held.
    fn held(id: usize, cx: &mut gpui::TestAppContext) -> bool {
        cx.update(|cx| {
            let toasts = Toasts::entity(cx);
            let shown = toasts.read(cx).shown();
            shown.iter().any(|toast| toast.id == id && toast.is_held())
        })
    }

    #[gpui::test]
    fn a_hold_ends_when_its_holder_goes_and_the_toast_runs_out(cx: &mut gpui::TestAppContext) {
        let undo = Toast::new(Outcome::Plain, "toast-queue-cleared").undo(|_| {});
        let id = cx.update(|cx| Toasts::post(undo, cx));
        let (stack, weak) = holder(cx);
        hold_as(&weak, &[id], cx);
        wait(Duration::from_secs(60), cx);
        assert!(up(id, cx) && held(id, cx));

        // the stack goes still holding, and lets go as it does
        drop(stack);
        hold_as(&weak, &[], cx);
        assert!(!held(id, cx));

        // nothing more is done to the toast, and it is gone once its time is up
        wait(LONG_LINGER - TICK, cx);
        assert!(up(id, cx));
        wait(TICK, cx);
        assert!(!up(id, cx));
    }

    #[gpui::test]
    fn a_holder_that_went_without_a_word_holds_nothing_once_another_begins(
        cx: &mut gpui::TestAppContext,
    ) {
        let id = cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, "plain"), cx));
        let (stack, weak) = holder(cx);
        hold_as(&weak, &[id], cx);
        drop(stack);
        wait(Duration::from_secs(60), cx);
        assert!(up(id, cx));

        // the stack of the window opened again says it holds nothing, which is all it takes
        let (_again, again) = holder(cx);
        hold_as(&again, &[], cx);
        assert!(!held(id, cx));
        wait(BRIEF_LINGER, cx);
        assert!(!up(id, cx));
    }

    #[gpui::test]
    fn one_holder_letting_go_leaves_what_another_holds(cx: &mut gpui::TestAppContext) {
        let post = |cx: &mut gpui::TestAppContext, key: &'static str| {
            cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, key), cx))
        };
        let (mine, yours, both) = (post(cx, "mine"), post(cx, "yours"), post(cx, "both"));
        let (first, first_weak) = holder(cx);
        let (_second, second_weak) = holder(cx);
        hold_as(&first_weak, &[mine, both], cx);
        hold_as(&second_weak, &[yours, both], cx);
        assert!(held(mine, cx) && held(yours, cx) && held(both, cx));

        // the first goes: only what it alone held runs again
        drop(first);
        hold_as(&first_weak, &[], cx);
        assert!(!held(mine, cx));
        assert!(held(yours, cx) && held(both, cx));
        wait(BRIEF_LINGER, cx);
        assert!(!up(mine, cx));
        assert!(up(yours, cx) && up(both, cx));

        hold_as(&second_weak, &[], cx);
        wait(BRIEF_LINGER, cx);
        assert!(!up(yours, cx) && !up(both, cx));
    }

    const TICK: Duration = Duration::from_millis(1);

    #[gpui::test]
    fn a_result_with_an_action_expires_after_the_longer_time(cx: &mut gpui::TestAppContext) {
        let expired = Rc::new(std::cell::Cell::new(false));
        let id = cx.update(|cx| {
            let expired = expired.clone();
            let toast = Toast::new(Outcome::Done, "toast-import-done")
                .open("toast-open-playlist", Target::Playlist("one".into()))
                .on_expire(move |_| expired.set(true));
            Toasts::post(toast, cx)
        });
        // newer toasts piled in front leave its clock running
        let plain = cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, "plain"), cx));
        cx.update(|cx| Toasts::post(Toast::new(Outcome::Info, "newer"), cx));
        wait(BRIEF_LINGER, cx);
        assert!(!up(plain, cx));
        assert!(up(id, cx));
        wait(LONG_LINGER - BRIEF_LINGER - TICK, cx);
        assert!(up(id, cx));
        assert!(!expired.get());
        wait(TICK, cx);
        assert!(!up(id, cx));
        assert!(expired.get());
    }

    #[gpui::test]
    fn a_loading_toast_stays_and_its_result_runs_its_clock_from_when_it_settles(
        cx: &mut gpui::TestAppContext,
    ) {
        let loading = Toast::new(Outcome::Loading, "toast-import-queued");
        let id = cx.update(|cx| Toasts::post(loading, cx));
        wait(Duration::from_secs(300), cx);
        assert!(up(id, cx));
        // the queued import starts: still loading, still staying
        cx.update(|cx| {
            Toasts::settle(id, Toast::new(Outcome::Loading, "toast-import-started"), cx)
        });
        wait(Duration::from_secs(300), cx);
        assert!(up(id, cx));
        // the result with Review gets its whole time from now
        let target = Target::Playlist("one".into());
        let result = Toast::new(Outcome::Done, "toast-import-done")
            .open_beside("toast-open-playlist", target.clone())
            .lead("toast-import-review", target, |_| {});
        cx.update(|cx| Toasts::settle(id, result, cx));
        wait(LONG_LINGER - TICK, cx);
        assert!(up(id, cx));
        wait(TICK, cx);
        assert!(!up(id, cx));
    }

    #[gpui::test]
    fn a_held_toast_closes_after_exactly_the_time_it_had_left(cx: &mut gpui::TestAppContext) {
        let id = cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, "plain"), cx));
        let ran = Duration::from_millis(2500);
        wait(ran, cx);
        hold(&[id], cx);
        wait(Duration::from_secs(60), cx);
        assert!(up(id, cx));
        hold(&[], cx);
        wait(BRIEF_LINGER - ran - TICK, cx);
        assert!(up(id, cx));
        wait(TICK, cx);
        assert!(!up(id, cx));
    }

    #[gpui::test]
    fn holding_one_toast_leaves_the_others_running(cx: &mut gpui::TestAppContext) {
        // a lasting toast the listener has focus in, as on the sync offer's buttons
        let offer = Toast::new(Outcome::Info, "offer")
            .action("continue", |_| {})
            .lasting();
        let offer = cx.update(|cx| Toasts::post(offer, cx));
        let held = cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, "held"), cx));
        hold(&[offer, held], cx);
        // results that arrive meanwhile close on time rather than pile up
        let later: Vec<usize> = (0..5)
            .map(|n| cx.update(|cx| Toasts::post(Toast::new(Outcome::Done, format!("{n}")), cx)))
            .collect();
        wait(BRIEF_LINGER, cx);
        assert!(later.iter().all(|&id| !up(id, cx)));
        assert!(up(offer, cx));
        assert!(up(held, cx));
        // a held toast settled into a new result stays held
        cx.update(|cx| Toasts::settle(held, Toast::new(Outcome::Done, "changed"), cx));
        wait(Duration::from_secs(60), cx);
        assert!(up(held, cx));
        hold(&[offer], cx);
        wait(BRIEF_LINGER, cx);
        assert!(!up(held, cx));
        assert!(up(offer, cx));
    }

    #[test]
    fn a_settled_toast_lives_its_whole_life_from_when_it_changes_and_comes_to_the_front() {
        let start = Instant::now();
        let mut loading = Toast::new(Outcome::Loading, "toast-import-started").begun(3, 3, start);
        // the loading toast was up a long while, its clock paused and run again
        loading.spent = Duration::from_secs(90);
        let newer = Toast::new(Outcome::Info, "plain").begun(4, 4, start);
        let changed = start + Duration::from_secs(95);
        let settled =
            Toast::new(Outcome::Info, "toast-import-stopped").begun(loading.id, 5, changed);
        assert_eq!(settled.id, 3);
        assert_eq!(settled.left_at(changed), Some(BRIEF_LINGER));
        let almost = changed + BRIEF_LINGER - TICK;
        assert_eq!(settled.left_at(almost), Some(TICK));
        assert_eq!(
            settled.left_at(changed + BRIEF_LINGER),
            Some(Duration::ZERO)
        );
        assert!(settled.order() > newer.order());
        // a toast with Undo settled in place keeps its longer life
        let undo = Toast::new(Outcome::Info, "undo")
            .undo(|_| {})
            .begun(3, 6, changed);
        assert_eq!(undo.left_at(changed), Some(LONG_LINGER));
    }

    #[test]
    fn repeated_playback_warnings_with_settings_actions_coalesce() {
        let warning = || {
            Toast::new(Outcome::Failed, "toast-settings-save-failed")
                .open("settings-local-music-folders", Target::MusicFolders)
        };
        assert!(warning().same(&warning()));
    }

    #[test]
    fn toasts_naming_different_numbers_stay_apart() {
        let partial = |total| {
            Toast::new(Outcome::Failed, "toast-import-partial")
                .count(10)
                .number("total", total)
        };
        assert!(partial(20).same(&partial(20)));
        assert!(!partial(20).same(&partial(30)));
    }

    #[test]
    fn toasts_leading_to_different_pages_stay_apart() {
        let partial = |playlist: &str| {
            let target = Target::Playlist(playlist.to_owned().into());
            Toast::new(Outcome::Warning, "toast-import-partial")
                .count(10)
                .open_beside("toast-open-playlist", target.clone())
                .lead("toast-import-review", target, |_| {})
        };
        assert!(partial("one").same(&partial("one")));
        assert!(!partial("one").same(&partial("two")));
    }
}
