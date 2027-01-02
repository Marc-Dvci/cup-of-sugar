//! How long a host keeps a page that came from the other, and what it fetches
//! with it.
//!
//! None of this is needed for the memory to be right: that is protocol.zig's, and
//! holds whatever is decided here. It is what lets a machine get on. A page is
//! some hundred microseconds away, and an instruction may need several at once:
//! its own, its data's and the tables' that lead to both. Two processors that
//! want the same page on two hosts would send it to and fro for ever, each
//! losing it before it could use it, unless a host keeps what it was given until
//! it has been of use. And a task that changes host needs all its memory there:
//! page by page that takes seconds, so its neighbours come along: all 64 of them,
//! until one is wanted back, and then more of them the more have come before.
//!
//! Everything here is a decision about numbers. What is done is in Straddle.zig.

const std = @import("std");

/// What a host remembers of a page.
pub const Seen = extern struct {
    /// When it came, or was first used since, or went, in units of `Clock`; 0 if it
    /// never did.
    since: u32 = 0,
    /// The processor that used it last: its place among the `User`s.
    user: u8 = 0,
    /// How often in a row it was back at once, and how often `soon`.
    fought: u8 = 0,
    back: u8 = 0,
    marks: Marks = .{},

    pub const Marks = packed struct(u8) {
        /// A processor here waits for the page and has not used it yet.
        awaited: bool = false,
        /// It came, or went, with another one: nobody had asked for it, nor has yet.
        beside: bool = false,
        /// It was written here since it came.
        written: bool = false,
        /// Whoever reads it here goes on to write it: it is asked for to be written
        /// at once, which saves the way there and back for the second.
        rewritten: bool = false,
        /// Its bytes here may not be as home's: each host's walkers marked their own.
        differs: bool = false,
        unused: u3 = 0,
    };
};

/// What is known of a processor here, or any other thread that uses the memory.
pub const User = extern struct {
    /// Since when it waits for a page, 0 if it does not.
    waits: u32 = 0,
    /// When it last got one.
    got: u32 = 0,
};

/// What home remembers of 64 pages that may be fetched together.
pub const Group = extern struct {
    /// How often one was fetched with another and wanted back before long, and when
    /// it last was.
    wrong: u32 = 0,
    at: u32 = 0,
};

/// About a microsecond: 1024 nanoseconds. Moments are odd, so that none is 0.
pub const Clock = u32;

/// A page that is back within this is fought over: the way there and back takes some
/// hundreds.
const at_once = 1_000;
/// A page that is back within this was wanted on both hosts.
const soon = 5_000;
/// How long a page is kept at most for a processor that waits for it and has not
/// come for it: one that is held still, or has no processor to run on itself.
const awaited_most = 10_000;
/// How long at most a page that is fought over is kept while its user waits for
/// another: doubled each time it was back, and at home. The two differ so that one
/// of two that each wait for what the other keeps lets go first.
const grip = 500;
/// When a page that may not go yet is looked at again, if nothing says when it may.
const look_again = 25;
/// A page that went with another and is wanted back within this was wrongly fetched.
const wrong_within = 2_000_000;
/// 64 pages of which one was are fetched one by one for so long, doubled each time, and
/// after so many times for good: what the kernel keeps of all programs side by side never
/// is one program's.
const apart = 200_000;
const apart_for_good = 3;
/// A page that was back soon is not given beside another one for so long.
const settles_in = 100_000;
/// A page that came within this counts as one of a run that is on its way here.
const run_within = 200_000;

pub const hold_doubles_most = 2;

fn hold(seen: Seen, hold_us: u32) u32 {
    return hold_us << @intCast(@min(seen.fought, hold_doubles_most));
}

/// The page came; or, `was_here` already, this host may write it from now on.
pub fn came(seen: Seen, now: Clock, was_here: bool) Seen {
    var next = seen;
    if (!was_here) {
        const ago = if (seen.since == 0) std.math.maxInt(u32) else now -% seen.since;
        next.fought = if (ago < at_once) @min(seen.fought + 1, hold_doubles_most) else seen.fought -| 1;
        next.back = if (ago < soon) @min(seen.back + 1, 7) else seen.back / 2;
    }
    next.since = now;
    next.marks.beside = !seen.marks.awaited;
    next.marks.written = false;
    return next;
}

/// A processor here uses the page, which it may.
pub fn used(seen: Seen, now: Clock, user: u8, writes: bool) Seen {
    var next = seen;
    // What it was given for begins only now.
    if (seen.marks.awaited or seen.marks.beside) next.since = now;
    next.user = user;
    next.marks.awaited = false;
    next.marks.beside = false;
    if (writes) next.marks.written = true;
    return next;
}

/// A processor here waits for the page: to write one it may read already, or not.
pub fn awaited(seen: Seen, upgrades: bool) Seen {
    var next = seen;
    next.marks.awaited = true;
    if (upgrades) next.marks.rewritten = true;
    return next;
}

/// The page goes, or this host may only read it from now on: with another that was
/// asked for, or asked for itself.
pub fn gone(seen: Seen, now: Clock, beside: bool) Seen {
    var next = seen;
    if (!seen.marks.written) next.marks.rewritten = false;
    next.since = now;
    next.marks.beside = beside;
    next.marks.written = false;
    return next;
}

/// Whether the page, which one of the two hosts asks for now, was wrongly fetched by
/// or for the other.
pub fn wasWrong(seen: Seen, now: Clock) bool {
    return seen.marks.beside and now -% seen.since < wrong_within;
}

/// One of the group's pages was.
pub fn wrong(group: Group, now: Clock) Group {
    return .{ .wrong = @min(group.wrong + 1, apart_for_good), .at = now };
}

/// Whether the group's pages are fetched together now.
pub fn goTogether(group: Group, now: Clock) bool {
    if (group.wrong == 0) return true;
    return group.wrong < apart_for_good and now -% group.at > @as(u32, apart) << @intCast(group.wrong - 1);
}

/// For how long still the page is not to go: 0 when it may.
pub fn keeps(seen: Seen, user: User, now: Clock, hold_us: u32, home: bool) u32 {
    if (seen.since == 0 or seen.marks.beside) return 0;
    const age = now -% seen.since;
    if (seen.marks.awaited) return if (age < awaited_most) look_again else 0;
    const held = hold(seen, hold_us);
    if (age < held) return held - age;
    if (seen.back < 2) return 0;
    const doubles: u5 = @intCast(@min(seen.back - 2, 4));
    const most = @as(u32, if (home) 2 * grip else grip) << doubles;
    if (age >= most) return 0;
    return if (user.waits != 0 or now -% user.got < hold_us) look_again else 0;
}

/// Whether the page is one of those that lately came, or went.
pub fn movedLately(seen: Seen, now: Clock) bool {
    return seen.since != 0 and now -% seen.since < run_within;
}

/// Whether the page may go beside another that was asked for: not one both hosts
/// lately wanted.
pub fn goesBeside(seen: Seen, now: Clock) bool {
    return seen.since == 0 or seen.back == 0 or now -% seen.since > @as(u32, settles_in) << @intCast(@min(seen.back, 4));
}

/// How many pages of its group go beside one asked for, `most` at most, when `moved` of
/// them have gone the same way already, or most of the 64 before them have (`runs`). A
/// group of which none was ever wanted back is taken to be all of one program's, as the
/// machine gives memory out (guest/linux/straddle), and goes whole.
pub fn besides(group: Group, moved: u32, runs: bool, most: u32) u32 {
    if (runs or group.wrong == 0) return most;
    return @min(@max(3, 2 * moved), most);
}

// ---------------------------------------------------------------------------

const testing = std.testing;

test "a page is kept for the processor it came for, until that has used it and a moment longer" {
    const waiting = awaited(.{}, false);
    const here = came(waiting, 1_001, false);
    try testing.expect(keeps(here, .{ .waits = 1 }, 1_001 + 9_000, 50, false) != 0);
    try testing.expectEqual(0, keeps(here, .{ .waits = 1 }, 1_001 + awaited_most, 50, false));
    const in_use = used(here, 9_001, 3, false);
    try testing.expectEqual(50, keeps(in_use, .{ .got = 9_001 }, 9_001, 50, false));
    try testing.expectEqual(0, keeps(in_use, .{ .got = 9_001 }, 9_051, 50, false));
}

test "a page that is always back soon is kept while its user waits for another, and at home for longer" {
    var seen: Seen = .{};
    var now: Clock = 1;
    for (0..3) |_| {
        seen = gone(seen, now, false);
        now += 2_000;
        seen = used(came(awaited(seen, false), now, false), now, 1, true);
    }
    try testing.expectEqual(3, seen.back);
    const waits: User = .{ .waits = now, .got = now };
    try testing.expect(keeps(seen, waits, now + 900, 50, false) != 0);
    try testing.expectEqual(0, keeps(seen, waits, now + 1_000, 50, false));
    try testing.expect(keeps(seen, waits, now + 1_900, 50, true) != 0);
    // Its user has all it needs, and has had it for a moment: it goes.
    try testing.expectEqual(0, keeps(seen, .{ .got = now }, now + 900, 50, true));
}

test "a page nobody used goes at once, and is no longer given beside another" {
    const here = came(.{}, 501, false);
    try testing.expectEqual(0, keeps(here, .{}, 501, 50, false));
    try testing.expect(wasWrong(here, 601));
    const back = came(gone(here, 601, false), 1_001, false);
    try testing.expect(!goesBeside(back, 50_001));
    try testing.expect(goesBeside(back, 1_000_001));
}

test "a page that is read and then written is asked for to be written, until it no longer is" {
    var seen = awaited(.{}, true);
    try testing.expect(seen.marks.rewritten);
    seen = gone(used(came(seen, 1, true), 3, 0, true), 5, false);
    try testing.expect(seen.marks.rewritten);
    seen = gone(used(came(awaited(seen, false), 9_001, false), 9_003, 0, false), 9_005, false);
    try testing.expect(!seen.marks.rewritten);
}

test "a group whose pages are wanted back is fetched one by one, longer each time" {
    const went = gone(used(came(.{}, 1, false), 1, 0, true), 101, true);
    try testing.expect(wasWrong(went, 50_001));
    try testing.expect(!wasWrong(went, 101 + wrong_within));
    try testing.expect(!wasWrong(gone(went, 101, false), 50_001));
    var group: Group = .{};
    try testing.expect(goTogether(group, 7));
    group = wrong(group, 1_001);
    try testing.expect(!goTogether(group, 1_001 + apart));
    try testing.expect(goTogether(group, 1_003 + apart));
    group = wrong(group, 1_003 + apart);
    try testing.expectEqual(2, group.wrong);
    try testing.expect(!goTogether(group, 1_003 + 3 * apart));
    try testing.expect(goTogether(group, 1_005 + 3 * apart));
    group = wrong(group, 1_005 + 3 * apart);
    try testing.expect(!goTogether(group, 1_005 + 3000 * apart));
}

test "a group goes whole until a page of it is wanted back, and then the more, the more have come before" {
    try testing.expectEqual(63, besides(.{}, 1, false, 63));
    const shared = wrong(.{}, 1_001);
    try testing.expectEqual(0, besides(shared, 9, false, 0));
    try testing.expectEqual(3, besides(shared, 1, false, 32));
    try testing.expectEqual(20, besides(shared, 10, false, 32));
    try testing.expectEqual(32, besides(shared, 40, false, 32));
    try testing.expectEqual(32, besides(shared, 0, true, 32));
}
