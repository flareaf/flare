//! A pin is posted only while it may be, and one with no definite answer is
//! settled by its own mailbox echo (docs/guidelines/delivery.md D15–D17;
//! docs/guidelines/envelopes.md E1). Each fault is proven to have hit the
//! pin's own post before its consequence is checked.

use flare_core::outcome::{DeleteForMe, Message, MessageState, ReferenceKind, SetPinned};

use super::{arrived, refs, shelf_is};
use crate::support::people::{connect, create_account, make_account, send};
use crate::support::proxy::{BlobFault, Proxy, Seen};
use crate::support::{Cell, Device, Running, eventually};

const TARGET: &str = "Fixture to pin";
const WARM: &str = "Fixture before the pin";
const AFTER: &str = "Fixture after the pin";

/// An application post to a group, not a commit.
fn message_post(seen: &Seen) -> Option<&str> {
    let path = seen.request.strip_prefix("POST ")?.split(' ').next()?;
    (path.starts_with("/v1/groups/") && path.ends_with("/messages")).then_some(path)
}

/// Ana behind a proxy and Ben, and a message of Ben's that Ana has.
struct Pair {
    proxy: Proxy,
    ana: Running,
    ben: Running,
    ana_chat: String,
    ben_chat: String,
    target: Message,
    /// Where Ana's posts to this chat go.
    path: String,
    // Keep the cell and install directories until the end.
    _cell: Cell,
    _ana_install: Device,
}

impl Pair {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let proxy = Proxy::start_streaming_mailbox(cell.port).await;
        let mut addr = cell.addr.clone();
        addr.base.clone_from(&proxy.base);
        let ana_install = Device::new(&addr);
        let ana = ana_install.start();
        create_account(&ana.core, "Ana").await;
        let ben = make_account(&cell, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        send(&ben.core, &ben_chat, TARGET).await;
        let target = arrived(&ana.core, &ana_chat, TARGET, MessageState::Received).await;
        // Ana's own text names the path her posts to this chat take.
        let mark = proxy.seen.lock().expect("the proxy's log").len();
        send(&ana.core, &ana_chat, WARM).await;
        arrived(&ben.core, &ben_chat, WARM, MessageState::Received).await;
        let path = eventually("Ana's text was posted", || async {
            proxy.seen.lock().expect("the proxy's log")[mark..]
                .iter()
                .filter(|seen| seen.status.contains(" 202 "))
                .find_map(message_post)
                .map(str::to_owned)
        })
        .await;
        Self {
            proxy,
            ana,
            ben,
            ana_chat,
            ben_chat,
            target,
            path,
            _cell: cell,
            _ana_install: ana_install,
        }
    }

    fn mark(&self) -> usize {
        self.proxy.seen.lock().expect("the proxy's log").len()
    }

    /// Posts to this chat since `mark`, with their answers.
    fn posts_since(&self, mark: usize) -> Vec<String> {
        self.proxy.seen.lock().expect("the proxy's log")[mark..]
            .iter()
            .filter(|seen| message_post(seen) == Some(self.path.as_str()))
            .map(|seen| seen.status.clone())
            .collect()
    }

    /// The next `times` posts are answered `status` with a `wait`, after
    /// the cell took the first one if `delivered`.
    fn refuse(&self, status: u16, code: &'static str, delivered: bool, times: usize, wait: u64) {
        for index in 0..times {
            self.proxy.fault(
                "POST /v1/groups/",
                BlobFault::Refuse {
                    status,
                    code,
                    retry_after: Some(wait),
                    after_forward: delivered && index == 0,
                },
            );
        }
    }

    async fn queue_pin(&self) {
        assert_eq!(
            self.ana
                .core
                .set_pinned(&self.ana_chat, &self.target.id, true)
                .await,
            SetPinned::Ok { pinned: true }
        );
    }

    /// Pins, and waits until the pin's own post got `status`.
    async fn pin_answered(&self, status: u16) {
        let mark = self.mark();
        self.queue_pin().await;
        let answer = format!(" {status} ");
        eventually("the pin's post got the injected answer", || async {
            let posts = self.posts_since(mark);
            (posts.len() == 1 && posts[0].contains(&answer)).then_some(())
        })
        .await;
    }

    async fn delete(&self) {
        assert!(matches!(
            self.ana
                .core
                .delete_for_me(&self.ana_chat, std::slice::from_ref(&self.target.id))
                .await,
            DeleteForMe::Deleted { count: 1 }
        ));
    }

    /// Ana's next text proves her queue moved past the pin: the cell
    /// answered its post before it is counted. Returns how many posts to this
    /// chat there were since `mark`.
    async fn barrier(&self, mark: usize) -> usize {
        send(&self.ana.core, &self.ana_chat, AFTER).await;
        arrived(&self.ana.core, &self.ana_chat, AFTER, MessageState::Sent).await;
        arrived(
            &self.ben.core,
            &self.ben_chat,
            AFTER,
            MessageState::Received,
        )
        .await;
        self.posts_since(mark).len()
    }

    async fn ben_has_no_pin(&self) {
        assert!(
            refs(&self.ben.core, Some(&self.ben_chat), ReferenceKind::Pinned)
                .await
                .is_empty(),
            "a pin reached Ben after its target was deleted"
        );
        assert!(
            refs(&self.ana.core, None, ReferenceKind::Pinned)
                .await
                .is_empty()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_whose_entry_is_gone_before_its_post_is_not_posted() {
    let pair = Pair::start().await;
    let mark = pair.mark();
    let (arrived_at_post, release) = pair.ana.core.hold_next_post();
    pair.queue_pin().await;
    // Sealed and about to be posted, holding no lock: deleting the target
    // removes the entry, as deletion does for a pin the cell cannot have.
    arrived_at_post.notified().await;
    assert!(pair.posts_since(mark).is_empty(), "not posted yet");
    pair.delete().await;
    release.notify_one();
    let posts = pair.barrier(mark).await;
    assert_eq!(posts, 1, "only Ana's later text was posted");
    pair.ben_has_no_pin().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_pin_of_a_message_deleted_meanwhile_never_reaches_peers() {
    let pair = Pair::start().await;
    // The cell refuses it before fanning it out.
    pair.refuse(429, "rate_limited", false, 1, 10);
    let mark = pair.mark();
    pair.pin_answered(429).await;
    shelf_is(&pair.ana.core, &pair.ana_chat, &[&pair.target.id]).await;
    pair.delete().await;
    assert_eq!(
        pair.barrier(mark).await,
        2,
        "the refused pin, then the text"
    );
    pair.ben_has_no_pin().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_pin_is_not_posted_again_once_its_target_is_deleted() {
    let pair = Pair::start().await;
    // A 503 before fan-out reads like any send with no definite answer:
    // the bytes might be at the cell, so they are kept, and only the check
    // right before posting stops them.
    pair.refuse(503, "unavailable", false, 1, 5);
    let mark = pair.mark();
    pair.pin_answered(503).await;
    pair.delete().await;
    assert_eq!(pair.barrier(mark).await, 2, "the pin once, then the text");
    pair.ben_has_no_pin().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_fanned_out_without_an_answer_is_settled_by_its_echo() {
    let pair = Pair::start().await;
    // The cell delivers it, its answer is lost, and every retry for longer
    // than this test waits gets no answer either: only the echo can settle.
    pair.refuse(502, "unavailable", true, 8, 5);
    let (arrived_at_post, release) = pair.ana.core.hold_next_post();
    pair.queue_pin().await;
    arrived_at_post.notified().await;
    assert_eq!(pair.ana.core.pending_pin_sends().await, Some(1), "pending");
    shelf_is(&pair.ana.core, &pair.ana_chat, &[&pair.target.id]).await;
    let mark = pair.mark();
    release.notify_one();
    eventually("the cell took the pin and its answer was lost", || async {
        let posts = pair.posts_since(mark);
        posts
            .first()
            .is_some_and(|status| status.contains(" 502 "))
            .then_some(())
    })
    .await;
    eventually("the echo settled Ana's pin as accepted", || async {
        (pair.ana.core.pending_pin_sends().await == Some(0)).then_some(())
    })
    .await;
    assert!(
        pair.posts_since(mark)
            .iter()
            .all(|status| !status.contains(" 202 ")),
        "no idempotent answer settled it"
    );
    shelf_is(&pair.ana.core, &pair.ana_chat, &[&pair.target.id]).await;
    shelf_is(&pair.ben.core, &pair.ben_chat, &[&pair.target.id]).await;
    // Only now Ben unpins, after an action Ana holds as accepted.
    assert_eq!(
        pair.ben
            .core
            .set_pinned(&pair.ben_chat, &pair.target.id, false)
            .await,
        SetPinned::Ok { pinned: false }
    );
    shelf_is(&pair.ana.core, &pair.ana_chat, &[]).await;
}
