//! Zero-cost intrusive doubly-linked list helpers.
//!
//! Used by lock-protected metadata registries (`Subproc::heaps`,
//! `HeapMeta::theaps`, `Tld::theaps`, and `HeapMeta::os_abandoned_pages`) so
//! every doubly-linked list shares one tested implementation.
//!
//! Heads and links are `Option<NonNull<Node>>`: `None` ends the list, and
//! zeroed memory is a valid empty head or detached node.

use core::marker::PhantomData;
use core::ptr::NonNull;

/// A link field of an intrusive list node: the next or previous node, if any.
pub(crate) type Link<N> = Option<NonNull<N>>;

/// Selects the `prev` and `next` link fields on an intrusive node type.
pub(crate) trait IntrusiveLinks {
    type Node;

    /// # Safety
    /// `node` must point to live metadata whose `prev` link slot is accessible.
    unsafe fn prev_slot(node: NonNull<Self::Node>) -> *mut Link<Self::Node>;

    /// # Safety
    /// `node` must point to live metadata whose `next` link slot is accessible.
    unsafe fn next_slot(node: NonNull<Self::Node>) -> *mut Link<Self::Node>;
}

/// Link `node` at the front of the list rooted at `*head`, returning the
/// previous head (if any).
///
/// # Safety
/// `head` must be exclusively writable, `node` must be detached and live, and
/// any existing head node must be live with exclusively writable link slots.
#[inline(always)]
pub(crate) unsafe fn push_front<L: IntrusiveLinks>(
    head: *mut Link<L::Node>,
    node: NonNull<L::Node>,
) -> Link<L::Node> {
    unsafe {
        let first = *head;
        *L::prev_slot(node) = None;
        *L::next_slot(node) = first;
        if let Some(first) = first {
            *L::prev_slot(first) = Some(node);
        }
        *head = Some(node);
        first
    }
}

/// Unlink `node` from the list rooted at `*head` and clear `node`'s links.
///
/// Tolerates an already-detached node (no `prev`, no `next`, and
/// `*head != node`) without modifying `*head`, matching idempotent removal on
/// `os_abandoned_pages`.
///
/// # Safety
/// `head` must be exclusively writable, `node` and any linked neighbors must be
/// live with exclusively writable link slots.
#[inline(always)]
pub(crate) unsafe fn unlink<L: IntrusiveLinks>(head: *mut Link<L::Node>, node: NonNull<L::Node>) {
    unsafe {
        let prev = *L::prev_slot(node);
        let next = *L::next_slot(node);
        if let Some(next) = next {
            *L::prev_slot(next) = prev;
        }
        if let Some(prev) = prev {
            *L::next_slot(prev) = next;
        } else if *head == Some(node) {
            *head = next;
        }
        *L::next_slot(node) = None;
        *L::prev_slot(node) = None;
    }
}

/// Non-mutating iterator over an intrusive list using `L::next_slot`.
pub(crate) struct IntrusiveIter<L: IntrusiveLinks> {
    current: Link<L::Node>,
    _marker: PhantomData<L>,
}

/// Create an iterator over the intrusive list starting at `head`.
///
/// The iterator reads a node's `next` link before yielding the node, so the
/// caller may unlink or free the node it was just given.
///
/// # Safety
/// Every reachable node in the list must remain live and its `next` link must
/// remain stable until the iterator advances past it.
#[inline(always)]
pub(crate) unsafe fn iter<L: IntrusiveLinks>(head: Link<L::Node>) -> IntrusiveIter<L> {
    IntrusiveIter {
        current: head,
        _marker: PhantomData,
    }
}

impl<L: IntrusiveLinks> Iterator for IntrusiveIter<L> {
    type Item = NonNull<L::Node>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.current?;
        // SAFETY: caller guarantees reachable nodes remain live while iterating.
        self.current = unsafe { *L::next_slot(node) };
        Some(node)
    }
}

/// The head of an intrusive list. Keep it under the lock that guards the
/// list's links (`AllocMutex<IntrusiveList<_>>`), so every mutation goes
/// through `&mut` access the lock hands out.
#[repr(transparent)]
pub(crate) struct IntrusiveList<L: IntrusiveLinks> {
    head: Link<L::Node>,
    _links: PhantomData<L>,
}

// SAFETY: the list only stores pointers to allocator metadata; the nodes are
// touched through it only by whoever holds the lock that owns the list.
unsafe impl<L: IntrusiveLinks> Send for IntrusiveList<L> {}

impl<L: IntrusiveLinks> IntrusiveList<L> {
    /// An empty list. Zeroed memory is also a valid empty list.
    pub(crate) const fn new() -> Self {
        Self {
            head: None,
            _links: PhantomData,
        }
    }

    /// A list whose only node is `node`, which must have clear links. For
    /// statics that start out linked to each other.
    pub(crate) const fn with_head(node: NonNull<L::Node>) -> Self {
        Self {
            head: Some(node),
            _links: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn head(&self) -> Link<L::Node> {
        self.head
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// Links `node` at the front and returns the previous front node.
    ///
    /// # Safety
    /// `node` must be live and detached, and every linked node must be live.
    #[inline(always)]
    pub(crate) unsafe fn push_front(&mut self, node: NonNull<L::Node>) -> Link<L::Node> {
        unsafe { push_front::<L>(&mut self.head, node) }
    }

    /// Unlinks `node` and clears its links; a detached node is left alone.
    ///
    /// # Safety
    /// `node` must be live and either linked in this list or detached, and
    /// every linked node must be live.
    #[inline(always)]
    pub(crate) unsafe fn unlink(&mut self, node: NonNull<L::Node>) {
        unsafe { unlink::<L>(&mut self.head, node) }
    }

    /// The node after `node`.
    ///
    /// # Safety
    /// `node` must be live and linked in this list.
    #[inline(always)]
    pub(crate) unsafe fn next(&self, node: NonNull<L::Node>) -> Link<L::Node> {
        // A list that links `node` is not empty.
        crate::internal::alloc_debug_assert!(!self.is_empty());
        unsafe { *L::next_slot(node) }
    }

    /// Iterates the nodes front to back. The borrow keeps the list unchanged
    /// for the iterator's lifetime.
    ///
    /// # Safety
    /// Every linked node must be live.
    #[inline(always)]
    pub(crate) unsafe fn iter(&self) -> IntrusiveIter<L> {
        unsafe { iter::<L>(self.head) }
    }
}

#[cfg(test)]
mod tests {
    use core::ptr;

    use super::*;

    struct TestNode {
        id: usize,
        prev: Link<TestNode>,
        next: Link<TestNode>,
    }

    impl TestNode {
        const fn new(id: usize) -> Self {
            Self {
                id,
                prev: None,
                next: None,
            }
        }
    }

    struct TestLinks;
    impl IntrusiveLinks for TestLinks {
        type Node = TestNode;

        unsafe fn prev_slot(node: NonNull<TestNode>) -> *mut Link<TestNode> {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).prev) }
        }

        unsafe fn next_slot(node: NonNull<TestNode>) -> *mut Link<TestNode> {
            unsafe { ptr::addr_of_mut!((*node.as_ptr()).next) }
        }
    }

    #[test]
    fn list_head_tracks_pushes_and_unlinks() {
        let mut list = IntrusiveList::<TestLinks>::new();
        let mut nodes = [TestNode::new(1), TestNode::new(2)];
        unsafe {
            let n0 = NonNull::new_unchecked(ptr::addr_of_mut!(nodes[0]));
            let n1 = NonNull::new_unchecked(ptr::addr_of_mut!(nodes[1]));
            assert!(list.is_empty());
            assert_eq!(list.push_front(n0), None);
            assert_eq!(list.push_front(n1), Some(n0));
            assert_eq!(list.head(), Some(n1));
            assert_eq!(list.next(n1), Some(n0));
            assert_eq!(list.iter().count(), 2);
            list.unlink(n1);
            assert_eq!(list.head(), Some(n0));
            list.unlink(n0);
            assert!(list.is_empty());
        }
    }

    #[test]
    fn push_unlink_and_iter_preserve_doubly_linked_invariants() {
        let mut head: Link<TestNode> = None;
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
            assert!((*n1.as_ptr()).prev.is_none() && (*n1.as_ptr()).next.is_none());
            assert_eq!(iter::<TestLinks>(head).count(), 2);

            // Idempotent unlink of already-detached node leaves head intact.
            unlink::<TestLinks>(&mut head, n1);
            assert_eq!(head, Some(n2));

            // Unlink head then tail.
            unlink::<TestLinks>(&mut head, n2);
            assert_eq!(head, Some(n0));
            unlink::<TestLinks>(&mut head, n0);
            assert!(head.is_none());
        }
    }
}
