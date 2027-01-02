const Keeping = @import("Keeping.zig");

pub const page_size = 4096;

pub const E = struct {
    pub const PERM = 1;
    pub const NOENT = 2;
    pub const IO = 5;
    pub const NOMEM = 12;
    pub const FAULT = 14;
    pub const BUSY = 16;
    pub const INVAL = 22;
    pub const NOTTY = 25;
    pub const FBIG = 27;
    pub const NOSPC = 28;
    pub const INTR = 4;
};

pub const Page = opaque {};
pub const Store = opaque {};
pub const File = opaque {};
pub const Inode = opaque {};
pub const Buckets = opaque {};
pub const VmFault = opaque {};

pub const parallel = struct {
    pub const Part = *const fn (*anyopaque, u32, u32) callconv(.c) void;
    extern fn virtax_parallel(work: Part, context: *anyopaque, parts: u32) void;
    pub const run = virtax_parallel;
};

extern fn virtax_random() u64;
/// A random 64 bits, from the kernel's generator.
pub const random = virtax_random;

pub const heap = struct {
    extern fn virtax_alloc(size: usize) ?*anyopaque;
    extern fn virtax_free(pointer: ?*anyopaque) void;
    extern fn virtax_copy_to_user(to: u64, from: *const anyopaque, size: usize) c_int;
    pub const free = virtax_free;
    pub const copyToUser = virtax_copy_to_user;

    pub fn make(comptime T: type) ?*T {
        return @ptrCast(@alignCast(virtax_alloc(@sizeOf(T)) orelse return null));
    }

    pub fn many(comptime T: type, count: u64) ?[*]T {
        return @ptrCast(@alignCast(virtax_alloc(@sizeOf(T) * count) orelse return null));
    }

    pub fn words(count: u64) ?[*]u64 {
        return @ptrCast(@alignCast(virtax_alloc(count * 8) orelse return null));
    }
};

extern fn virtax_nap() void;
extern fn virtax_full_barrier() void;
/// smp_mb(): every access before it is ordered before every access after it,
/// loads and stores alike, on every processor.
pub const fullBarrier = virtax_full_barrier;
/// Sleeps a millisecond or so.
pub const nap = virtax_nap;

pub const lock = struct {
    extern fn virtax_lock() void;
    extern fn virtax_unlock() void;
    extern fn virtax_buckets_new(count: u32) ?*Buckets;
    extern fn virtax_buckets_free(table: *Buckets) void;
    extern fn virtax_bucket_lock(table: *Buckets, bucket: u32) void;
    extern fn virtax_bucket_unlock(table: *Buckets, bucket: u32) void;
    pub const hold = virtax_lock;
    pub const release = virtax_unlock;
    pub const newBuckets = virtax_buckets_new;
    pub const freeBuckets = virtax_buckets_free;
    pub const holdBucket = virtax_bucket_lock;
    pub const releaseBucket = virtax_bucket_unlock;
};

pub const store = struct {
    extern fn virtax_store_counts(of: *Store, held: *u64, away: *u64) void;
    pub const counts = virtax_store_counts;
    extern fn virtax_store_new() ?*Store;
    extern fn virtax_store_free(of: *Store) void;
    extern fn virtax_store_get(of: *Store, index: u64) ?*Page;
    extern fn virtax_store_get_ref(of: *Store, index: u64) ?*Page;
    extern fn virtax_store_absent(of: *Store, index: u64) bool;
    extern fn virtax_store_offer(of: *Store, index: u64, offered: *Page, failed: *c_int) ?*Page;
    extern fn virtax_store_lay(of: *Store, first: u64, count: u64, pages: [*]*Page, fresh: [*]bool, offset: u64, bytes: u64, laid: *u64) c_int;
    pub const lay = virtax_store_lay;
    extern fn virtax_store_mark_absent(of: *Store, index: u64) void;
    extern fn virtax_store_take(of: *Store, index: u64) ?*Page;
    extern fn virtax_store_next(of: *Store, index: *u64) bool;
    extern fn virtax_store_export(of: *Store, to: *File) c_int;
    extern fn virtax_store_slot(of: *Store, index: u64) u64;
    extern fn virtax_store_entry(of: *Store, index: u64) u64;
    extern fn virtax_store_look(of: *Store, index: u64, entry: *u64) ?*Page;
    extern fn virtax_store_put_away(of: *Store, index: u64, page: *Page, slot: u64) bool;
    extern fn virtax_store_restore(of: *Store, index: u64, slot: u64, page: *Page) bool;
    pub const restore = virtax_store_restore;
    extern fn virtax_store_hold(of: *Store) void;
    extern fn virtax_store_put(of: *Store) void;
    pub const hold = virtax_store_hold;
    pub const put = virtax_store_put;
    extern fn virtax_store_bring(of: *Store, index: u64, entry: u64, page: *Page, brought: *bool) ?*Page;
    extern fn virtax_store_drop(of: *Store, index: u64, page: *Page) bool;
    extern fn virtax_store_next_page(of: *Store, index: *u64) bool;
    extern fn virtax_store_read(of: *Store, index: u64, bounce: *Page) ?*Page;
    extern fn virtax_store_set(of: *Store, index: u64, page: *Page) c_int;
    extern fn virtax_store_unzero(of: *Store, index: u64, page: *Page) ?*Page;
    pub const set = virtax_store_set;
    pub const unzero = virtax_store_unzero;
    pub const new = virtax_store_new;
    pub const free = virtax_store_free;
    pub const get = virtax_store_get;
    pub const getRef = virtax_store_get_ref;
    pub const isAbsent = virtax_store_absent;
    pub const offer = virtax_store_offer;
    pub const markAbsent = virtax_store_mark_absent;
    pub const take = virtax_store_take;
    pub const next = virtax_store_next;
    pub const writeTo = virtax_store_export;
    pub const slot = virtax_store_slot;
    /// The whole entry of a page put away: its slot plus one, and the
    /// writing it was put away in (Away.slotOf takes the slot from it).
    pub const entry = virtax_store_entry;
    /// The page at `index`, or null with its whole entry in `entry` (0 where
    /// the store has neither), from one look: never `get` then `entry`, as a
    /// page brought back between them is in neither.
    pub const look = virtax_store_look;
    pub const putAway = virtax_store_put_away;
    pub const bring = virtax_store_bring;
    pub const drop = virtax_store_drop;
    pub const nextPage = virtax_store_next_page;
    pub const read = virtax_store_read;
};

pub const page = struct {
    extern fn virtax_page_new() ?*Page;
    extern fn virtax_page_copy(to: *Page, from: *Page) void;
    extern fn virtax_page_of(bytes: *const anyopaque) ?*Page;
    extern fn virtax_page_fill(page: *Page, bytes: *const anyopaque) void;
    extern fn virtax_page_put(put: *Page) void;
    extern fn virtax_page_to_user(to: u64, page: *Page) c_int;
    extern fn virtax_page_from_user(page: *Page, from: u64) c_int;
    pub const fromUser = virtax_page_from_user;
    extern fn virtax_page_is_zero(page: *Page) bool;
    extern fn virtax_resched() void;
    pub const toUser = virtax_page_to_user;
    pub const isZero = virtax_page_is_zero;
    extern fn virtax_page_is_same(one: *Page, other: *Page) bool;
    pub const isSame = virtax_page_is_same;
    pub const resched = virtax_resched;
    extern fn virtax_page_get(held: *Page) void;
    extern fn virtax_page_mapped(which: *Page) bool;
    extern fn virtax_page_pinned(which: *Page) bool;
    /// Whether a device may be reading into the page, or out of it, right now.
    pub const isPinned = virtax_page_pinned;
    extern fn virtax_page_only_held(which: *Page) bool;
    /// Whether nobody holds a page of a memory's but the memory.
    pub const isOnlyHeld = virtax_page_only_held;
    extern fn virtax_page_mark(to: *Page, from: *Page) void;
    /// Gives a page table's entries the marks that `from`, another copy of the
    /// same table, has on them.
    pub const mark = virtax_page_mark;
    extern fn virtax_zero_page() *Page;
    extern fn virtax_insert(fault: *VmFault, inserted: *Page, write: bool) u32;
    extern fn virtax_insert_near(fault: *VmFault, offset: i64, inserted: *Page) bool;
    pub const new = virtax_page_new;
    pub const copy = virtax_page_copy;
    /// A page of its own with these bytes; and one of this host's alone that takes them.
    pub const of = virtax_page_of;
    pub const fill = virtax_page_fill;
    pub const put = virtax_page_put;
    pub const get = virtax_page_get;
    pub const isMapped = virtax_page_mapped;
    pub const zero = virtax_zero_page;
    pub const insert = virtax_insert;
    pub const insertNear = virtax_insert_near;
};

pub const file = struct {
    extern fn virtax_file_open(path: [*:0]const u8, write: bool, size: *u64) ?*File;
    extern fn virtax_file_close(which: *File) void;
    extern fn virtax_file_page(from: *File, index: u64, into: *Page) c_int;
    extern fn virtax_file_data(of: *File, from: u64, data: *u64, hole: *u64) c_int;
    extern fn virtax_file_open_away(path: [*:0]const u8, size: *u64) ?*File;
    extern fn virtax_file_in_memory(which: *File) bool;
    extern fn virtax_file_write_at(to: *File, index: u64, page: *Page) c_int;
    extern fn virtax_file_read_at(from: *File, index: u64, page: *Page) c_int;
    extern fn virtax_file_read_run(from: *File, first: u64, pages: [*]*Page, count: u32) c_int;
    extern fn virtax_file_write_run(to: *File, first: u64, pages: [*]*Page, count: u32) c_int;
    extern fn virtax_file_start(of: *File, first: u64, last: u64) c_int;
    extern fn virtax_file_finish(of: *File, first: u64, last: u64) void;
    extern fn virtax_file_written_back(of: *File) c_int;
    extern fn virtax_file_open_direct(path: [*:0]const u8) ?*File;
    extern fn virtax_file_tidy(of: *File, listed: u64) void;
    extern fn virtax_file_cached(of: *File) u64;
    pub const open = virtax_file_open;
    pub const close = virtax_file_close;
    pub const readPage = virtax_file_page;
    pub const data = virtax_file_data;
    pub const openAway = virtax_file_open_away;
    pub const inMemory = virtax_file_in_memory;
    pub const writeAt = virtax_file_write_at;
    pub const readAt = virtax_file_read_at;
    pub const readRun = virtax_file_read_run;
    pub const writeRun = virtax_file_write_run;
    pub const run_pages = 64;
    pub const start = virtax_file_start;
    pub const finish = virtax_file_finish;
    pub const writtenBack = virtax_file_written_back;
    pub const openDirect = virtax_file_open_direct;
    pub const tidy = virtax_file_tidy;
    pub const cached = virtax_file_cached;
};

pub const inode = struct {
    extern fn virtax_inode_new() ?*Inode;
    extern fn virtax_inode_free(which: *Inode) void;
    extern fn virtax_zap(of: *Inode, first: u64, count: u64) void;
    extern fn virtax_protect(of: *Inode, first: u64, count: u64) bool;
    extern fn virtax_inode_mapped(of: *Inode) bool;
    extern fn virtax_protect_writes(of: *Inode, first: u64, count: u64) void;
    /// As `protect`, without cleaning them.
    pub const protectWrites = virtax_protect_writes;
    pub const mapped = virtax_inode_mapped;
    pub const new = virtax_inode_new;
    pub const free = virtax_inode_free;
    pub const zap = virtax_zap;
    pub const protect = virtax_protect;
};

/// The link by which a straddling memory's two hosts keep its pages the same
/// (c/straddle.c): what each may do with every page, what is sent and arrives,
/// and those who wait.
pub const straddle = struct {
    pub const Straddle = opaque {};
    /// Gathers pages of one settlement, to tell them together.
    pub const Teller = opaque {};
    extern fn virtax_straddle_is_home(of: *Straddle) bool;
    extern fn virtax_straddle_next(of: *Straddle) ?*Straddle;
    extern fn virtax_straddle_set_next(of: *Straddle, next: ?*Straddle) void;
    extern fn virtax_straddle_is_broken(of: *Straddle) bool;
    extern fn virtax_straddle_states(of: *Straddle) [*]u16;
    extern fn virtax_straddle_settling(of: *Straddle) u32;
    extern fn virtax_straddle_changed(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_owes(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_times(of: *Straddle, offset: u64) u32;
    extern fn virtax_straddle_changed_again(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_unchanged(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_sent(of: *Straddle, offset: u64) ?*Page;
    extern fn virtax_straddle_keep_sent(of: *Straddle, offset: u64, sent: ?*Page) void;
    extern fn virtax_straddle_ahead(of: *Straddle) u32;
    extern fn virtax_straddle_is_flushing(of: *Straddle) bool;
    extern fn virtax_straddle_seen(of: *Straddle) [*]Keeping.Seen;
    extern fn virtax_straddle_users(of: *Straddle) [*]Keeping.User;
    extern fn virtax_straddle_groups(of: *Straddle) [*]Keeping.Group;
    extern fn virtax_straddle_user() u32;
    extern fn virtax_straddle_now() u32;
    extern fn virtax_straddle_hold_us(of: *Straddle) u32;
    extern fn virtax_straddle_send(of: *Straddle, offset: u64, kind: u32, right: u32, content: u32, also: u64, going: ?*Page) void;
    extern fn virtax_straddle_tell_page(of: *Straddle, offset: u64, page: ?*Page, teller: ?*Teller) void;
    extern fn virtax_straddle_forget(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_same(of: *Straddle, offset: u64, page: *Page) void;
    extern fn virtax_straddle_unsum(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_is_told(of: *Straddle, offset: u64, page: ?*Page) bool;
    extern fn virtax_straddle_told_in(of: *Straddle, offset: u64) u64;
    extern fn virtax_straddle_soon(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_change(page: *Page, told: *const anyopaque) void;
    extern fn virtax_straddle_pump(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_pump_soon(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_drain(of: *Straddle) void;
    extern fn virtax_straddle_wake(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_later(of: *Straddle, offset: u64, kind: u32, right: u32, in_us: u32) void;
    extern fn virtax_straddle_park(of: *Straddle, offset: u64, right: u32) void;
    extern fn virtax_straddle_unpark(of: *Straddle, offset: u64) void;
    extern fn virtax_straddle_unpark_all(of: *Straddle) void;
    extern fn virtax_straddle_gave_beside(of: *Straddle) void;
    extern fn virtax_straddle_hold(of: *Straddle) void;
    extern fn virtax_straddle_put(of: *Straddle) void;
    extern fn virtax_straddle_wait(of: *Straddle, offset: u64, write: bool, fault: *VmFault, most_us: u32) bool;
    pub const isHome = virtax_straddle_is_home;
    /// The next of the memory's links, at home, where it may have several: read under a bucket.
    pub const next = virtax_straddle_next;
    pub const setNext = virtax_straddle_set_next;
    pub const isBroken = virtax_straddle_is_broken;
    /// Two bytes for each page of the memory: a protocol.Page.
    pub const states = virtax_straddle_states;
    /// Whether and how the memory settles: a protocol.Settling.
    pub const settling = virtax_straddle_settling;
    /// Notes a page written since the last settlement, for the next.
    pub const changed = virtax_straddle_changed;
    /// How many settlements in a row the page has changed in, or, of one that stays
    /// open, has not.
    pub const times = virtax_straddle_times;
    pub const changedAgain = virtax_straddle_changed_again;
    pub const unchanged = virtax_straddle_unchanged;
    /// The bytes of a page that stays open as they were sent last, null for zeros.
    pub const sent = virtax_straddle_sent;
    pub const keepSent = virtax_straddle_keep_sent;
    /// Notes a page to be answered for once the next settlement is whole, and has
    /// one made soon.
    pub const owes = virtax_straddle_owes;
    /// How many pages at most come along with one that is asked for.
    pub const ahead = virtax_straddle_ahead;
    /// Whether home is having everything back: it gives nothing beside then.
    pub const isFlushing = virtax_straddle_is_flushing;
    /// What this host remembers of each page, and of each thread that uses the
    /// memory: `user` is the one that asks.
    pub const seen = virtax_straddle_seen;
    pub const users = virtax_straddle_users;
    /// What home remembers of each 64 pages.
    pub const groups = virtax_straddle_groups;
    pub const user = virtax_straddle_user;
    pub const now = virtax_straddle_now;
    pub const holdUs = virtax_straddle_hold_us;
    /// Puts a message on the page's link, which takes over `going`, its page's
    /// bytes. `also` says which others of the 64 pages around it are asked for as it
    /// is. `pump` sends it, once no lock is held.
    pub const send = virtax_straddle_send;
    /// Tells home what a page of the settlement under way is, null for zeros, which nothing
    /// writes meanwhile: as its changes, when what home has of it is known. Until away may
    /// write the page no more, which `forget` says, what was told of it is kept.
    pub const tellPage = virtax_straddle_tell_page;
    pub const forget = virtax_straddle_forget;
    /// Keeps a page as it is now, which is as home's own copy is: away is about to write it.
    pub const same = virtax_straddle_same;
    /// Home gives the page to be written.
    pub const unsum = virtax_straddle_unsum;
    /// Whether the page is as home was told it last, or gave it; and in which settlement
    /// that was, 0 for none.
    pub const isTold = virtax_straddle_is_told;
    pub const toldIn = virtax_straddle_told_in;
    /// It is to be told in a moment.
    pub const soon = virtax_straddle_soon;
    /// Makes the changes of a page that settled in it, which nobody else has.
    pub const change = virtax_straddle_change;
    pub const pump = virtax_straddle_pump;
    /// Has another thread do it, when a lock is held.
    pub const pumpSoon = virtax_straddle_pump_soon;
    /// Waits, with no lock held, while much is still to be sent.
    pub const drain = virtax_straddle_drain;
    pub const wake = virtax_straddle_wake;
    /// Has the message arrive again in `in_us` microseconds.
    pub const later = virtax_straddle_later;
    /// Keeps an ask until `unpark`, which has it arrive again.
    pub const park = virtax_straddle_park;
    pub const unpark = virtax_straddle_unpark;
    pub const unparkAll = virtax_straddle_unpark_all;
    pub const gaveBeside = virtax_straddle_gave_beside;
    pub const hold = virtax_straddle_hold;
    pub const put = virtax_straddle_put;
    /// Waits, as the fault may, until the page may be used or the answer came: or for
    /// `most_us` at most, when that is not 0. False when neither did.
    pub const wait = virtax_straddle_wait;
};

/// How a fault that must wait for room may wait, and its answers.
pub const fault = struct {
    extern fn virtax_fault_waiting(fault: *VmFault) u32;
    extern fn virtax_fault_is_workers() bool;
    /// Whether it is a kernel worker that faults, for someone else.
    pub const isWorkers = virtax_fault_is_workers;
    extern fn virtax_fault_release(fault: *VmFault) void;
    extern fn virtax_fault_retry() u32;
    extern fn virtax_fault_nopage() u32;
    pub const Waiting = enum(u32) { in_place = 0, after_release = 1, not_at_all = 2 };
    pub fn waiting(of: *VmFault) Waiting {
        return @fromBackingInt(@intCast(virtax_fault_waiting(of)));
    }
    pub const release = virtax_fault_release;
    pub const retry = virtax_fault_retry;
    pub const nopage = virtax_fault_nopage;
};

/// The module's test hooks (VIRTAX_MODULE_TEST_HOOKS): each answers as a
/// module without them would, unless a test set it.
pub const hooks = struct {
    extern fn virtax_names_as_loaded_anew() u64;
    /// For the module's tests only (as_loaded_anew): N, the next region is
    /// named as the N-th of a module loaded anew; 0, as ever. A module built
    /// without the hooks has an inline function answering 0 here (c/hooks.h).
    pub const asLoadedAnew = virtax_names_as_loaded_anew;
    extern fn virtax_refuse_runs_buffer() bool;
    pub const refuseRunsBuffer = virtax_refuse_runs_buffer;
    extern fn virtax_hold_written_taken() void;
    extern fn virtax_hold_written_protected() void;
    /// For the module's tests only (hold_written_taken, hold_written_protected):
    /// hold a streak of written() once its marks are taken, and once its pages
    /// are protected. A module built without the hooks has an empty inline
    /// function here (c/hooks.h).
    pub const holdWrittenTaken = virtax_hold_written_taken;
    pub const holdWrittenProtected = virtax_hold_written_protected;
    extern fn virtax_hold_write() void;
    /// For the module's tests only (hold_write): holds a write() once it has
    /// let the module's lock go, before it lays anything. A module built
    /// without the hooks has an empty inline function here (c/hooks.h).
    pub const holdWrite = virtax_hold_write;
    extern fn virtax_hold_freeze_protect() void;
    extern fn virtax_hold_copied() void;
    /// For the module's tests only (hold_freeze_protect, hold_copied): hold a
    /// freeze once its new own layer is on top, before it protects; hold a
    /// fault once it copied a page up, before it looks at what maps the page
    /// below. A module built without the hooks has empty inline functions
    /// here (c/hooks.h).
    pub const holdFreezeProtect = virtax_hold_freeze_protect;
    pub const holdCopied = virtax_hold_copied;
    extern fn virtax_hold_freeze_faults() void;
    /// For the module's tests only (hold_freeze_faults): holds a freeze once
    /// its new chain is in place, before it waits for the faults on the chain
    /// before. A module built without the hooks has an empty inline function
    /// here (c/hooks.h).
    pub const holdFreezeFaults = virtax_hold_freeze_faults;
    extern fn virtax_hold_merge_gathering() void;
    /// For the module's tests only (hold_merge_gathering): holds a merge once
    /// it has brought its layers' pages back, before it gathers them.
    pub const holdMergeGathering = virtax_hold_merge_gathering;
    extern fn virtax_hold_merge_gathered() void;
    /// For the module's tests only (hold_merge_gathered): holds a merge once
    /// it has gathered its layers' pages with the module's lock not held,
    /// before it takes that lock to put the merged layer in place.
    pub const holdMergeGathered = virtax_hold_merge_gathered;
    extern fn virtax_hold_looked() void;
    /// For the module's tests only (hold_looked): holds a look for a layer's
    /// page that did not find it in memory, before it goes on. A module built
    /// without the hooks has an empty inline function here (c/hooks.h).
    pub const holdLooked = virtax_hold_looked;
};

pub const away = struct {
    extern fn virtax_kept_add(slot: u64, page: *Page) void;
    extern fn virtax_kept_get(slot: u64) ?*Page;
    extern fn virtax_kept_take(slot: u64) ?*Page;
    extern fn virtax_kept_copy(slot: u64, into: *Page) bool;
    extern fn virtax_fail_writeback() bool;
    extern fn virtax_fail_read() bool;
    extern fn virtax_hold_writeback() void;
    extern fn virtax_away_report_failed(failure: c_int, pages: u64, restored: u64, with_next: bool) void;
    pub const keptAdd = virtax_kept_add;
    pub const keptGet = virtax_kept_get;
    pub const keptTake = virtax_kept_take;
    pub const keptCopy = virtax_kept_copy;
    pub const failWriteback = virtax_fail_writeback;
    pub const failRead = virtax_fail_read;
    pub const holdWriteback = virtax_hold_writeback;
    pub const reportFailed = virtax_away_report_failed;
    extern fn virtax_held_pages() u64;
    extern fn virtax_away_kick() void;
    extern fn virtax_away_writer_waits() void;
    extern fn virtax_away_writer_done() void;
    extern fn virtax_away_hurried() bool;
    pub const writerWaits = virtax_away_writer_waits;
    pub const writerDone = virtax_away_writer_done;
    pub const hurried = virtax_away_hurried;
    extern fn virtax_away_found_full() void;
    pub const foundFull = virtax_away_found_full;
    extern fn virtax_away_flush_soon() void;
    extern fn virtax_away_freed() void;
    extern fn virtax_away_seen() u64;
    extern fn virtax_away_wait(seen: u64) c_int;
    extern fn virtax_away_now() u64;
    extern fn virtax_away_pause() void;
    extern fn virtax_away_rest() void;
    extern fn virtax_away_hold_read() void;
    extern fn virtax_away_hold_judged() void;
    extern fn virtax_away_steered() u32;
    extern fn virtax_away_hold_listed() void;
    extern fn virtax_away_dying() bool;
    pub const held = virtax_held_pages;
    pub const kick = virtax_away_kick;
    pub const flush = virtax_away_flush_soon;
    pub const freed = virtax_away_freed;
    pub const seen = virtax_away_seen;
    pub const wait = virtax_away_wait;
    pub const now = virtax_away_now;
    pub const pause = virtax_away_pause;
    pub const rest = virtax_away_rest;
    /// For the module's tests only (hold_reads): holds an unlocked read
    /// before it reads, once, while a test asks. A module built without
    /// the hooks has an empty inline function here (c/hooks.h).
    pub const holdRead = virtax_away_hold_read;
    /// For the module's tests only (hold_reads): holds the read held
    /// before it read again, once read and before what it read is judged.
    pub const holdJudged = virtax_away_hold_judged;
    /// For the module's tests only (steer_slot): the slot plus one the
    /// next slot taken is, or 0.
    pub const steered = virtax_away_steered;
    /// For the module's tests only (hold_listed): holds a read of pages put
    /// away once it has their entries and before it counts itself.
    pub const holdListed = virtax_away_hold_listed;
    pub const dying = virtax_away_dying;
};
