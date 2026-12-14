//! Keep the newest unsent absolute position during a slow write. A button,
//! scroll, key or control record ends the run: never move a click or a release
//! to the other side of a later position.
use protocol::desktop::Message;
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex},
    time::Duration,
};

const INPUT_LIMIT: usize = 256;
const CLIPBOARD_LIMIT: usize = 32;

#[derive(Default)]
struct Pending {
    input: VecDeque<Message>,
    clipboard: VecDeque<Message>,
}

#[derive(Default)]
pub struct DesktopQueue {
    pending: Mutex<Pending>,
    wake: Condvar,
}

impl DesktopQueue {
    /// Overflow of non-replaceable events still tears down the session.
    pub fn push(&self, msg: Message) -> bool {
        let mut pending = self.pending.lock().unwrap();
        let (queue, limit) = if matches!(msg, Message::Clipboard { .. }) {
            (&mut pending.clipboard, CLIPBOARD_LIMIT)
        } else {
            (&mut pending.input, INPUT_LIMIT)
        };
        if matches!(msg, Message::Absolute { .. })
            && matches!(queue.back(), Some(Message::Absolute { .. }))
        {
            queue.pop_back();
        }
        if queue.len() >= limit {
            return false;
        }
        queue.push_back(msg);
        drop(pending);
        self.wake.notify_one();
        true
    }

    pub fn next(&self, timeout: Duration) -> Option<Message> {
        let (mut pending, _) = self
            .wake
            .wait_timeout_while(self.pending.lock().unwrap(), timeout, |p| {
                p.input.is_empty() && p.clipboard.is_empty()
            })
            .unwrap();
        pending
            .input
            .pop_front()
            .or_else(|| pending.clipboard.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::InputEvent;

    #[test]
    fn slow_writer_keeps_click_and_drag_endpoints_and_prioritizes_release() {
        let queue = DesktopQueue::default();
        let position = |x| Message::Absolute { x, y: 9 };
        let button = |down| Message::Input(InputEvent::MouseButton { button: 0, down });
        let clip = protocol::desktop::clipboard_chunks(1, "hello")
            .unwrap()
            .remove(0);
        assert!(queue.push(clip.clone()));
        for x in 0..1000 {
            assert!(queue.push(position(x)));
        }
        assert!(queue.push(button(true)));
        for x in 1000..2000 {
            assert!(queue.push(position(x)));
        }
        assert!(queue.push(button(false)));
        assert!(queue.push(Message::ReleaseAll));
        for msg in [
            position(999),
            button(true),
            position(1999),
            button(false),
            Message::ReleaseAll,
            clip,
        ] {
            assert_eq!(queue.next(Duration::ZERO), Some(msg));
        }
        assert_eq!(queue.next(Duration::ZERO), None);
    }

    #[test]
    fn movement_never_crosses_a_keyboard_scroll_release_or_visibility_boundary() {
        let queue = DesktopQueue::default();
        let position = |x| Message::Absolute { x, y: 17 };
        let mut expected = Vec::new();
        for (i, barrier) in [
            Message::Input(InputEvent::Key(protocol::KeyEvent {
                msg: protocol::MsgType::Down,
                hid_usage: 4,
                modifiers: 0,
            })),
            Message::Input(InputEvent::Scroll { dx: -1, dy: 2 }),
            Message::Input(InputEvent::Key(protocol::KeyEvent {
                msg: protocol::MsgType::Up,
                hid_usage: 4,
                modifiers: 0,
            })),
            Message::ReleaseAll,
            Message::Active {
                visible: false,
                clipboard: false,
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(queue.push(position(0)));
            let latest = position(i as u16 + 1);
            assert!(queue.push(latest.clone()));
            assert!(queue.push(barrier.clone()));
            expected.extend([latest, barrier]);
        }
        for record in expected {
            assert_eq!(queue.next(Duration::ZERO), Some(record));
        }
        assert_eq!(queue.next(Duration::ZERO), None);
    }

    #[test]
    fn full_queue_only_replaces_a_trailing_move() {
        let queue = DesktopQueue::default();
        for _ in 1..INPUT_LIMIT {
            assert!(queue.push(Message::ReleaseAll));
        }
        assert!(queue.push(Message::Absolute { x: 1, y: 2 }));
        assert!(queue.push(Message::Absolute { x: 3, y: 4 }));
        assert!(!queue.push(Message::ReleaseAll));
    }
}
