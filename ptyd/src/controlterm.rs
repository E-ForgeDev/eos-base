//! Control/manager side of a pseudoterminal (PTY).
use std::cell::RefCell;
use std::rc::{Rc, Weak};

use syscall::error::{Error, Result, EAGAIN, EINVAL, EWOULDBLOCK};
use syscall::flag::{EventFlags, F_GETFL, F_SETFL, O_ACCMODE, O_NONBLOCK};

use crate::pty::Pty;
use crate::resource::Resource;

/// Read side of a pipe
pub struct PtyControlTerm {
    pty: Rc<RefCell<Pty>>,
    flags: usize,
    notified_read: bool,
    notified_write: bool,
}

impl PtyControlTerm {
    pub fn new(pty: Rc<RefCell<Pty>>, flags: usize) -> Self {
        PtyControlTerm {
            pty,
            flags,
            notified_read: false,
            notified_write: false,
        }
    }
}

impl Resource for PtyControlTerm {
    fn pty(&self) -> Weak<RefCell<Pty>> {
        Rc::downgrade(&self.pty)
    }

    fn flags(&self) -> usize {
        self.flags
    }

    fn path(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.pty.borrow_mut().path(buf)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.notified_read = false;

        let mut pty = self.pty.borrow_mut();

        if let Some(packet) = pty.miso.pop_front() {
            let mut i = 0;

            while i < buf.len() && i < packet.len() {
                buf[i] = packet[i];
                i += 1;
            }

            if i < packet.len() {
                let packet_remaining = &packet[i..];
                let mut new_packet = Vec::with_capacity(packet_remaining.len() + 1);
                new_packet.push(packet[0]);
                new_packet.extend(packet_remaining);
                pty.miso.push_front(new_packet);
            }

            Ok(i)
        } else if self.flags & O_NONBLOCK == O_NONBLOCK || Rc::weak_count(&self.pty) == 0 {
            Err(Error::new(EAGAIN))
        } else {
            Err(Error::new(EWOULDBLOCK))
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let mut pty = self.pty.borrow_mut();

        if pty.mosi.len() >= 64 {
            return Err(Error::new(EWOULDBLOCK));
        }

        pty.input(buf);

        Ok(buf.len())
    }

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }

    fn fcntl(&mut self, cmd: usize, arg: usize) -> Result<usize> {
        match cmd {
            F_GETFL => Ok(self.flags),
            F_SETFL => {
                self.flags = (self.flags & O_ACCMODE) | (arg & !O_ACCMODE);
                Ok(0)
            }
            _ => Err(Error::new(EINVAL)),
        }
    }

    fn fevent(&mut self) -> Result<EventFlags> {
        self.notified_read = false; // resend
        self.notified_write = false;
        Ok(self.events())
    }

    fn events(&mut self) -> EventFlags {
        let mut events = EventFlags::empty();

        let pty = self.pty.borrow();
        // If pty is stopped (e.g. `tcflush(fd, TCOOFF)`), do not send the event
        // to the terminal to write the characters to the screen.
        if pty.stopped {
            return EventFlags::empty();
        }
        if pty.miso.front().is_some() {
            if !self.notified_read {
                self.notified_read = true;
                events |= syscall::EVENT_READ;
            }
        } else {
            self.notified_read = false;
        }

        // R-F72: announce writability only while the input queue has room, and clear the flag when
        // it is full, mirroring how `notified_read` tracks `miso` above. Before this, `events()`
        // set EVENT_WRITE whenever `notified_write` was false without looking at `mosi`, and only
        // `fevent()` (an epoll ADD/MOD) cleared it. A level-triggered client that re-registers only
        // when its own write interest changes -- alacritty_terminal 0.25.1, the engine COSMIC
        // Terminal ships -- then never heard that a full queue had drained after one EWOULDBLOCK,
        // and stopped passing the user's keystrokes to the shell (read from the source).
        if pty.mosi.len() < 64 {
            if !self.notified_write {
                self.notified_write = true;
                events |= syscall::EVENT_WRITE;
            }
        } else {
            self.notified_write = false;
        }

        events
    }

    fn timeout(&self, count: u64) {
        let mut pty = self.pty.borrow_mut();
        pty.timeout(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(flags: usize) -> (Rc<RefCell<Pty>>, PtyControlTerm) {
        let pty = Rc::new(RefCell::new(Pty::new(0)));
        let term = PtyControlTerm::new(pty.clone(), flags);
        (pty, term)
    }

    fn set_mosi(pty: &Rc<RefCell<Pty>>, n: usize) {
        let mut p = pty.borrow_mut();
        p.mosi.clear();
        for _ in 0..n {
            p.mosi.push_back(vec![0u8]);
        }
    }

    fn writable(f: EventFlags) -> bool {
        f.contains(syscall::EVENT_WRITE)
    }
    fn readable(f: EventFlags) -> bool {
        f.contains(syscall::EVENT_READ)
    }

    #[test]
    fn an_empty_queue_is_announced_writable_once() {
        let (_pty, mut term) = control(0);
        assert!(writable(term.events()), "an empty queue is writable");
        assert!(
            !writable(term.events()),
            "writability is not repeated until it changes"
        );
    }

    #[test]
    fn a_full_queue_is_not_announced_writable() {
        let (pty, mut term) = control(0);
        set_mosi(&pty, 64);
        assert!(
            !writable(term.events()),
            "a full input queue (64) must not be writable"
        );
    }

    #[test]
    fn one_short_of_full_still_has_room() {
        let (pty, mut term) = control(0);
        set_mosi(&pty, 63);
        assert!(writable(term.events()), "63 < 64, so there is still room");
    }

    #[test]
    fn writability_is_rearmed_after_the_queue_drains() {
        let (pty, mut term) = control(0);
        assert!(
            writable(term.events()),
            "an empty queue is writable at first"
        );
        set_mosi(&pty, 64);
        let _ = term.events(); // full
        let _ = term.events(); // still full
        set_mosi(&pty, 0); // the slave read its input, freeing the queue
        assert!(
            writable(term.events()),
            "after the queue drains, writability must be announced again"
        );
    }

    #[test]
    fn a_stopped_pty_announces_nothing() {
        let (pty, mut term) = control(0);
        pty.borrow_mut().stopped = true;
        set_mosi(&pty, 0);
        assert_eq!(term.events(), EventFlags::empty());
    }

    #[test]
    fn read_readiness_follows_the_output_queue() {
        let (pty, mut term) = control(0);
        assert!(!readable(term.events()), "no output queued, not readable");
        pty.borrow_mut().miso.push_back(vec![0u8, b'x']);
        assert!(
            readable(term.events()),
            "queued output is announced readable"
        );
    }
}
