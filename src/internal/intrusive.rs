//! Zero-cost intrusive doubly-linked list helpers.
//!
//! Used by lock-protected metadata registries (`Subproc::heaps`,
//! `HeapMeta::theaps`, `Tld::theaps`, and `HeapMeta::os_abandoned_pages`) so
//! every doubly-linked list shares one tested implementation.

use core::marker::PhantomData;
use core::ptr::{self, NonNull};

/// Selects the `prev` and `next` raw pointer fields on an intrusive node type.
pub(crate) trait IntrusiveLinks {
    type Node;

    /// # Safety
    /// `node` must point to live metadata whose `prev` link slot is accessible.
    unsafe fn prev_slot(node: NonNull<Self::Node>) -> *mut *mut Self::Node;

    /// # Safety
    /// `node` must point to live metadata whose `next` link slot is accessible.
    unsafe fn next_slot(node: NonNull<Self::Node>) -> *mut *mut Self::Node;
}

/// Link `node` at the front of the list rooted at `*head`, returning the
/// previous head (if any).
///
/// # Safety
/// `head` must be exclusively writable, `node` must be detached and live, and
/// any existing head node must be live with exclusively writable link slots.
#[inline(always)]
pub(crate) unsafe fn push_front<L: IntrusiveLinks>(
    head: *mut *mut L::Node,
    node: NonNull<L::Node>,
) -> Option<NonNull<L::Node>> {
    unsafe {
        let first = NonNull::new(*head);
        *L::prev_slot(node) = ptr::null_mut();
        *L::next_slot(node) = first.map_or(ptr::null_mut(), NonNull::as_ptr);
        if let Some(first) = first {
            *L::prev_slot(first) = node.as_ptr();
        }
        *head = node.as_ptr();
        first
    }
}

/// Unlink `node` from the list rooted at `*head` and clear `node`'s links.
///
/// Tolerates an already-detached node (`prev == null`, `next == null`,
/// `*head != node`) without modifying `*head`, matching idempotent removal on
/// `os_abandoned_pages`.
///
/// # Safety
/// `head` must be exclusively writable, `node` and any linked neighbors must be
/// live with exclusively writable link slots.
#[inline(always)]
pub(crate) unsafe fn unlink<L: IntrusiveLinks>(head: *mut *mut L::Node, node: NonNull<L::Node>) {
    unsafe {
        let prev = NonNull::new(*L::prev_slot(node));
        let next = NonNull::new(*L::next_slot(node));
        if let Some(next) = next {
            *L::prev_slot(next) = prev.map_or(ptr::null_mut(), NonNull::as_ptr);
        }
        if let Some(prev) = prev {
            *L::next_slot(prev) = next.map_or(ptr::null_mut(), NonNull::as_ptr);
        } else if ptr::eq(*head, node.as_ptr()) {
            *head = next.map_or(ptr::null_mut(), NonNull::as_ptr);
        }
        *L::next_slot(node) = ptr::null_mut();
        *L::prev_slot(node) = ptr::null_mut();
    }
}

/// Non-mutating iterator over an intrusive list using `L::next_slot`.
pub(crate) struct IntrusiveIter<L: IntrusiveLinks> {
    current: Option<NonNull<L::Node>>,
    _marker: PhantomData<L>,
}

/// Create an iterator over the intrusive list starting at `head`.
///
/// # Safety
/// Every reachable node in the list must remain live and its `next` link must
/// remain stable until the iterator advances past it.
#[inline(always)]
pub(crate) unsafe fn iter<L: IntrusiveLinks>(head: *mut L::Node) -> IntrusiveIter<L> {
    IntrusiveIter {
        current: NonNull::new(head),
        _marker: PhantomData,
    }
}

impl<L: IntrusiveLinks> Iterator for IntrusiveIter<L> {
    type Item = NonNull<L::Node>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.current?;
        // SAFETY: caller guarantees reachable nodes remain live while iterating.
        self.current = NonNull::new(unsafe { *L::next_slot(node) });
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestNode {
        id: usize,
        prev: *mut TestNode,
        next: *mut TestNode,
    }

    impl TestNode {
        const fn new(id: usize) -> Self {
            Self {
                id,
                prev: ptr::null_mut(),
                next: ptr::null_mut(),
            }
        }
    }

    struct TestLinks;
    impl IntrusiveLinks for TestLinks {
        type Node = TestNode;

        unsafe fn prev_slot(node: NonNull<TestNode>) -> *mut *mut TestNode {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).prev) }
        }

        unsafe fn next_slot(node: NonNull<TestNode>) -> *mut *mut TestNode {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).next) }
        }
    }

    #[test]
    fn push_unlink_and_iter_preserve_doubly_linked_invariants() {
        let mut head: *mut TestNode = ptr::null_mut();
        let mut nodes = [TestNode::new(1), TestNode::new(2), TestNode::new(3)];
        unsafe {
            let n0 = NonNull::new_unchecked(ptr::addr_of_mut!(nodes[0]));
            let n1 = NonNull::new_unchecked(ptr::addr_of_mut!(nodes[1]));
            let n2 = NonNull::new_unchecked(ptr::addr_of_mut!(nodes[2]));
            assert_eq!(push_front::<TestLinks>(&mut head, n0), None);
            assert_eq!(push_front::<TestLinks>(&mut head, n1), Some(n0));
            assert_eq!(push_front::<TestLinks>(&mut head, n2), Some(n1));

            let ids: [usize; 3] = {
                let mut out = [0; 3];
                for (slot, node) in out.iter_mut().zip(iter::<TestLinks>(head)) {
                    *slot = (*node.as_ptr()).id;
                }
                out
            };
            assert_eq!(ids, [3, 2, 1]);

            // Unlink middle.
            unlink::<TestLinks>(&mut head, n1);
            assert!((*n1.as_ptr()).prev.is_null() && (*n1.as_ptr()).next.is_null());
            assert_eq!(iter::<TestLinks>(head).count(), 2);

            // Idempotent unlink of already-detached node leaves head intact.
            unlink::<TestLinks>(&mut head, n1);
            assert_eq!(head, n2.as_ptr());

            // Unlink head then tail.
            unlink::<TestLinks>(&mut head, n2);
            assert_eq!(head, n0.as_ptr());
            unlink::<TestLinks>(&mut head, n0);
            assert!(head.is_null());
        }
    }
}
