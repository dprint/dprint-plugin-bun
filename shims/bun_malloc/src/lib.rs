//! Bun allocates with its own 64-bit allocator (`bun_malloc`), which has
//! mimalloc's interface. These are the functions of it that Bun's crates call,
//! on top of Rust's allocator.
//!
//! What matters to Bun's arenas is that a heap frees all of its blocks at once,
//! so the blocks of a heap are in a list.

use std::alloc::Layout;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

/// What mimalloc aligns every block to (`MI_MAX_ALIGN_SIZE`).
pub const MI_MAX_ALIGN_SIZE: usize = 16;

/// Allocator options. There are no options here, so setting one is a no-op.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Opt {
  ShowErrors = 0,
  Verbose = 2,
  ArenaEagerCommit = 4,
  PurgeDecommits = 5,
  AllowLargeOsPages = 6,
  ReserveHugeOsPages = 7,
  ReserveOsMemory = 9,
  PurgeDelay = 15,
  DisallowOsAlloc = 17,
  OsTag = 18,
  ArenaReserve = 23,
  ArenaPurgeMult = 24,
  DisallowArenaAlloc = 26,
  RetryOnOom = 27,
  GuardedMin = 29,
  GuardedMax = 30,
  GuardedSampleRate = 32,
  AllowThp = 43,
  MinimalPurgeSize = 44,
  ArenaMaxObjectSize = 45,
  ProfileAllocInterval = 48,
  ProfileInuseInterval = 49,
  ProfileTimeInterval = 50,
  ProfileSampleRate = 51,
  Scavenger = 55,
  PurgeHoles = 56,
  PurgeHolesMinInterval = 58,
  PurgeHolesLargeFloor = 60,
  PurgeHolesLargeFloorEpochs = 61,
}

impl Opt {
  pub fn set(self, _value: isize) {}
}

/// Non-Windows allocations never retry on temporary OS refusal.
pub mod patient {
  pub use super::mi_heap_malloc_auto_align;
  pub use super::mi_heap_realloc_aligned;
  pub use super::mi_heap_zalloc_aligned;
  pub use super::mi_malloc_aligned;
  pub use super::mi_malloc_auto_align;
  pub use super::mi_realloc;
  pub use super::mi_realloc_aligned;
  pub use super::mi_zalloc_aligned;
  pub use super::mi_zalloc_auto_align;
}

/// `mi_heap_t`. Its alignment leaves the low bits of a pointer to it free,
/// which is where a block keeps its own alignment.
#[repr(transparent)]
pub struct Heap(UnsafeCell<HeapInner>);

#[repr(C, align(64))]
struct HeapInner {
  /// The sentinel of the list of the blocks.
  blocks: Header,
}

// SAFETY: every list mutation holds `lock()`.
unsafe impl Sync for Heap {}

/// `mi_malloc`
pub fn mi_malloc(size: usize) -> *mut c_void {
  allocate(ptr::null(), size, MI_MAX_ALIGN_SIZE, false)
}

/// `mi_zalloc`
pub fn mi_zalloc(size: usize) -> *mut c_void {
  allocate(ptr::null(), size, MI_MAX_ALIGN_SIZE, true)
}

/// `mi_calloc`
pub fn mi_calloc(count: usize, size: usize) -> *mut c_void {
  match count.checked_mul(size) {
    Some(size) => allocate(ptr::null(), size, MI_MAX_ALIGN_SIZE, true),
    None => ptr::null_mut(),
  }
}

/// `mi_malloc_aligned`
pub fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
  allocate(ptr::null(), size, alignment, false)
}

/// `mi_zalloc_aligned`
pub fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
  allocate(ptr::null(), size, alignment, true)
}

/// `mi_malloc_auto_align`
pub fn mi_malloc_auto_align(size: usize, alignment: usize) -> *mut c_void {
  allocate(ptr::null(), size, alignment, false)
}

/// `mi_zalloc_auto_align`
pub fn mi_zalloc_auto_align(size: usize, alignment: usize) -> *mut c_void {
  allocate(ptr::null(), size, alignment, true)
}

/// `mi_realloc`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_realloc(block: *mut c_void, new_size: usize) -> *mut c_void {
  // SAFETY: the caller guarantees the block
  unsafe { reallocate(None, block, new_size, MI_MAX_ALIGN_SIZE) }
}

/// `mi_realloc_aligned`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_realloc_aligned(block: *mut c_void, new_size: usize, alignment: usize) -> *mut c_void {
  // SAFETY: the caller guarantees the block
  unsafe { reallocate(None, block, new_size, alignment) }
}

/// `mi_expand`, which grows a block where it is or fails. It always fails here.
///
/// # Safety
/// None.
pub unsafe fn mi_expand(_block: *mut c_void, _new_size: usize) -> *mut c_void {
  ptr::null_mut()
}

/// `mi_free`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_free(block: *mut c_void) {
  // SAFETY: the caller guarantees the block
  unsafe { release(block) }
}

/// `mi_free_size`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_free_size(block: *mut c_void, _size: usize) {
  // SAFETY: the caller guarantees the block
  unsafe { release(block) }
}

/// `mi_free_size_aligned`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_free_size_aligned(block: *mut c_void, _size: usize, _alignment: usize) {
  // SAFETY: the caller guarantees the block
  unsafe { release(block) }
}

/// `mi_usable_size`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_usable_size(block: *const c_void) -> usize {
  if block.is_null() {
    return 0;
  }
  // SAFETY: the header comes before a live block
  unsafe { (*header_of(block.cast_mut())).size }
}

/// `mi_is_in_heap_region`: every non-null pointer that Bun asks about is a block.
pub fn mi_is_in_heap_region(block: *const c_void) -> bool {
  !block.is_null()
}

/// `mi_heap_new`
pub fn mi_heap_new() -> Option<&'static Heap> {
  let heap = Box::into_raw(Box::new(Heap(UnsafeCell::new(HeapInner {
    blocks: Header {
      size: 0,
      prev: ptr::null_mut(),
      next: ptr::null_mut(),
      owner: 0,
    },
  }))));
  // preserve the allocation provenance so `mi_heap_destroy` can free it without
  // invalidating provenance through `&'static Heap`
  let _ = heap.expose_provenance();
  // SAFETY: the heap was allocated above, and an empty list is its sentinel alone
  unsafe {
    let sentinel = sentinel_of(heap);
    (*sentinel).prev = sentinel;
    (*sentinel).next = sentinel;
    Some(&*heap)
  }
}

/// `mi_heap_main`: the heap of what is allocated without one. Its blocks are
/// not freed together, so they are not in a list.
pub fn mi_heap_main() -> &'static Heap {
  static MAIN: OnceLock<&'static Heap> = OnceLock::new();
  MAIN.get_or_init(|| mi_heap_new().expect("main heap"))
}

/// `mi_heap_destroy`: frees the heap and every block that is still in it.
///
/// # Safety
/// `heap` has to be null, `mi_heap_main()`, or a live heap of `mi_heap_new`, and
/// none of its blocks may be used afterwards.
pub unsafe fn mi_heap_destroy(heap: *const Heap) {
  if heap.is_null() || ptr::eq(heap, mi_heap_main()) {
    return;
  }
  let heap = ptr::with_exposed_provenance_mut::<Heap>(heap.addr());
  let _guard = lock();
  // SAFETY: the caller guarantees the heap, whose list has only live blocks
  unsafe {
    let sentinel = sentinel_of(heap);
    let mut header = (*sentinel).next;
    while header != sentinel {
      let next = (*header).next;
      deallocate(header);
      header = next;
    }
    drop(Box::from_raw(heap));
  }
}

/// `mi_heap_allocated_bytes`
pub fn mi_heap_allocated_bytes(heap: &'static Heap) -> usize {
  let _guard = lock();
  let mut total = 0usize;
  // SAFETY: the heap is live and the lock guards its block list
  unsafe {
    let sentinel = sentinel_of(heap);
    let mut header = (*sentinel).next;
    while header != sentinel {
      total = total.saturating_add((*header).size);
      header = (*header).next;
    }
  }
  total
}

/// `mi_heap_malloc`
pub fn mi_heap_malloc(heap: &'static Heap, size: usize) -> *mut c_void {
  allocate(heap, size, MI_MAX_ALIGN_SIZE, false)
}

/// `mi_heap_zalloc`
pub fn mi_heap_zalloc(heap: &'static Heap, size: usize) -> *mut c_void {
  allocate(heap, size, MI_MAX_ALIGN_SIZE, true)
}

/// `mi_heap_malloc_aligned`
pub fn mi_heap_malloc_aligned(heap: &'static Heap, size: usize, alignment: usize) -> *mut c_void {
  allocate(heap, size, alignment, false)
}

/// `mi_heap_zalloc_aligned`
pub fn mi_heap_zalloc_aligned(heap: &'static Heap, size: usize, alignment: usize) -> *mut c_void {
  allocate(heap, size, alignment, true)
}

/// `mi_heap_malloc_auto_align`
pub fn mi_heap_malloc_auto_align(heap: &'static Heap, size: usize, alignment: usize) -> *mut c_void {
  allocate(heap, size, alignment, false)
}

/// `mi_heap_realloc`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_heap_realloc(heap: &'static Heap, block: *mut c_void, new_size: usize) -> *mut c_void {
  // SAFETY: the caller guarantees the block
  unsafe { reallocate(Some(heap), block, new_size, MI_MAX_ALIGN_SIZE) }
}

/// `mi_heap_realloc_aligned`
///
/// # Safety
/// `block` has to be null or a live block of this allocator.
pub unsafe fn mi_heap_realloc_aligned(
  heap: &'static Heap,
  block: *mut c_void,
  new_size: usize,
  alignment: usize,
) -> *mut c_void {
  // SAFETY: the caller guarantees the block
  unsafe { reallocate(Some(heap), block, new_size, alignment) }
}

/// `mi_collect`: Rust's allocator has nothing to give back.
pub fn mi_collect(_force: bool) {}

/// `mi_on_thread_idle`: nothing to sweep.
pub fn mi_on_thread_idle() {}

/// `mi_on_thread_idle_start`
///
/// # Safety
/// None.
pub unsafe fn mi_on_thread_idle_start() -> bool {
  false
}

/// `mi_on_thread_idle_end`
pub fn mi_on_thread_idle_end() {}

/// `mi_process_info`
#[allow(clippy::too_many_arguments)]
pub fn mi_process_info(
  elapsed_msecs: Option<&mut usize>,
  user_msecs: Option<&mut usize>,
  system_msecs: Option<&mut usize>,
  current_rss: Option<&mut usize>,
  peak_rss: Option<&mut usize>,
  current_commit: Option<&mut usize>,
  peak_commit: Option<&mut usize>,
  page_faults: Option<&mut usize>,
) {
  for out in [
    elapsed_msecs,
    user_msecs,
    system_msecs,
    current_rss,
    peak_rss,
    current_commit,
    peak_commit,
    page_faults,
  ]
  .into_iter()
  .flatten()
  {
    *out = 0;
  }
}

/// `mi_stats`
pub fn mi_stats() -> &'static str {
  ""
}

/// What comes right before every block.
#[repr(C)]
struct Header {
  /// The size that was asked for.
  size: usize,
  /// The neighbors in the list of the heap, or null when the block is in none.
  prev: *mut Header,
  next: *mut Header,
  /// The heap that the block is in, or zero, with the binary logarithm of the
  /// alignment of the allocation in the low bits.
  owner: usize,
}

const HEADER_SIZE: usize = size_of::<Header>();
const ALIGN_BITS: usize = 0b11_1111;

impl Header {
  fn new(size: usize, align: usize, heap: *const Heap) -> Header {
    Header {
      size,
      prev: ptr::null_mut(),
      next: ptr::null_mut(),
      owner: heap as usize | align.trailing_zeros() as usize,
    }
  }

  fn align_of(owner: usize) -> usize {
    1 << (owner & ALIGN_BITS)
  }

  fn heap_of(owner: usize) -> *const Heap {
    (owner & !ALIGN_BITS) as *const Heap
  }

  fn layout_of(size: usize, owner: usize) -> Layout {
    let align = Self::align_of(owner);
    // SAFETY: it was a valid layout when the block was allocated
    unsafe { Layout::from_size_align_unchecked(size + offset_for(align), align) }
  }

  fn layout(&self) -> Layout {
    Self::layout_of(self.size, self.owner)
  }

  /// How far the block is from the start of its allocation.
  fn offset(&self) -> usize {
    offset_for(Self::align_of(self.owner))
  }
}

fn offset_for(align: usize) -> usize {
  HEADER_SIZE.next_multiple_of(align)
}

fn allocate(heap: *const Heap, size: usize, align: usize, zeroed: bool) -> *mut c_void {
  if !align.is_power_of_two() {
    return ptr::null_mut();
  }
  let align = align.max(MI_MAX_ALIGN_SIZE);
  let offset = offset_for(align);
  let Some(layout) = size
    .checked_add(offset)
    .and_then(|total| Layout::from_size_align(total, align).ok())
  else {
    return ptr::null_mut();
  };
  // SAFETY: the layout has the size of the header at least
  let base = unsafe {
    match zeroed {
      true => std::alloc::alloc_zeroed(layout),
      false => std::alloc::alloc(layout),
    }
  };
  if base.is_null() {
    return ptr::null_mut();
  }
  let heap = if ptr::eq(heap, mi_heap_main()) {
    ptr::null()
  } else {
    heap
  };
  // SAFETY: the allocation has room for the header before the block
  unsafe {
    let block = base.add(offset);
    let header = header_of(block.cast());
    header.write(Header::new(size, align, heap));
    if !heap.is_null() {
      let _guard = lock();
      link(heap, header);
    }
    block.cast()
  }
}

/// `heap`: where the block has to be afterwards, or `None` for where it is.
unsafe fn reallocate(heap: Option<*const Heap>, block: *mut c_void, new_size: usize, align: usize) -> *mut c_void {
  if !align.is_power_of_two() {
    return ptr::null_mut();
  }
  let wanted_heap = heap.map(|heap| {
    if ptr::eq(heap, mi_heap_main()) {
      ptr::null()
    } else {
      heap
    }
  });
  if block.is_null() {
    return allocate(wanted_heap.unwrap_or(ptr::null()), new_size, align, false);
  }
  // SAFETY: the caller guarantees a live block, which has a header
  unsafe {
    let header = header_of(block);
    // read only the immutable caller-owned fields via raw pointers before acquiring `lock()`
    let old_size = (*header).size;
    let old_owner = (*header).owner;
    let old_align = Header::align_of(old_owner);
    let old_heap = Header::heap_of(old_owner);
    let old_offset = offset_for(old_align);
    let old_layout = Header::layout_of(old_size, old_owner);
    let stays = wanted_heap.is_none_or(|heap| heap == old_heap) && align <= old_align;
    if !stays {
      let new_block = allocate(wanted_heap.unwrap_or(old_heap), new_size, align, false);
      if !new_block.is_null() {
        ptr::copy_nonoverlapping(block.cast::<u8>(), new_block.cast::<u8>(), old_size.min(new_size));
        release(block);
      }
      return new_block;
    }
    let Some(new_total) = new_size.checked_add(old_offset) else {
      return ptr::null_mut();
    };
    if Layout::from_size_align(new_total, old_align).is_err() {
      return ptr::null_mut();
    }
    // the neighbors point at the header, which moves
    let _guard = lock();
    let new_base = std::alloc::realloc(block.cast::<u8>().sub(old_offset), old_layout, new_total);
    if new_base.is_null() {
      return ptr::null_mut();
    }
    let new_block = new_base.add(old_offset);
    let new_header = header_of(new_block.cast());
    (*new_header).size = new_size;
    if !old_heap.is_null() {
      (*(*new_header).prev).next = new_header;
      (*(*new_header).next).prev = new_header;
    }
    new_block.cast()
  }
}

unsafe fn release(block: *mut c_void) {
  if block.is_null() {
    return;
  }
  // SAFETY: the caller guarantees a live block, which has a header
  unsafe {
    let header = header_of(block);
    if !Header::heap_of((*header).owner).is_null() {
      let _guard = lock();
      (*(*header).prev).next = (*header).next;
      (*(*header).next).prev = (*header).prev;
    }
    deallocate(header);
  }
}

/// Frees the allocation of a block that is in no list anymore.
unsafe fn deallocate(header: *mut Header) {
  // SAFETY: the caller guarantees the header of a live block
  unsafe {
    let layout = (*header).layout();
    let base = header.add(1).cast::<u8>().sub((*header).offset());
    std::alloc::dealloc(base, layout);
  }
}

/// Puts a block at the end of the list of a heap.
unsafe fn link(heap: *const Heap, header: *mut Header) {
  // SAFETY: the caller guarantees the heap and the header, and holds the lock
  unsafe {
    let sentinel = sentinel_of(heap);
    let last = (*sentinel).prev;
    (*header).prev = last;
    (*header).next = sentinel;
    (*last).next = header;
    (*sentinel).prev = header;
  }
}

unsafe fn sentinel_of(heap: *const Heap) -> *mut Header {
  // SAFETY: the caller guarantees a live heap
  unsafe { ptr::addr_of_mut!((*(*heap).0.get()).blocks) }
}

unsafe fn header_of(block: *mut c_void) -> *mut Header {
  // SAFETY: the caller guarantees a block, which comes after its header
  unsafe { block.cast::<Header>().sub(1) }
}

/// A block can be freed on another thread than the one of its heap.
fn lock() -> MutexGuard<'static, ()> {
  static LOCK: Mutex<()> = Mutex::new(());
  LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
