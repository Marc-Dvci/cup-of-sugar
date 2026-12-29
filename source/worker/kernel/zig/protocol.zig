//! Who may use each page of a memory that lies on two hosts at once.
//!
//! One page has one writer, or any number of readers. The host the machine is
//! at home on keeps the account: it knows what the other host, away, may do
//! with each page. Home gives and takes; away asks. A host gives up what it
//! may do before it says so, and gains it only when it is told, so that at no
//! time may one write what the other may read.
//!
//! A page table is written by a third: the processor's own walker, which marks
//! an entry it goes by accessed or dirty, and on some processors is taken to
//! write every table it reads. The machine has its walkers come by addresses of
//! their own, so that a host can tell them from its programs, and lets them write
//! a page it may only read. All they write is marks, each host's in its own copy:
//! a host that gives up a page it only read sends the marks along, and none is
//! lost to who writes the page next.
//!
//! Away may be lost at any moment. A memory that *settles* is safe from that:
//! home never sees anything away did that it could not carry on from. Away gives
//! up a page it changed only after it has settled: with its processors held
//! still, it sends home every page it changed since it last did, and then the
//! word that these are all. The processors are held still only while those pages are
//! told from the rest (`cut`): each is copied once they run again, and by whoever
//! would write it first if that comes sooner. Home takes the pages together, once the
//! word is there, and not one of them before. So home has at every moment the machine as it was
//! at one settlement, whole, and that is what it goes on with when away is lost:
//! what away did since, nobody saw.
//!
//! This is the whole of the rules, and nothing here touches a page, a lock or
//! a link: each function takes what a host knows of one page and says what it
//! knows next and what must be done, in the order the fields of `Step` have. The
//! test below walks every state two hosts can reach by them.

pub const Right = enum(u2) {
    none = 0,
    read = 1,
    write = 2,

    pub fn covers(has: Right, wanted: Right) bool {
        return @backingInt(has) >= @backingInt(wanted);
    }
};

pub const Side = enum { home, away };

/// What a host knows of one page.
pub const Page = packed struct(u16) {
    /// What this host may do with the page.
    here: Right = .none,
    /// What the other may, as home accounts for it; away never knows, and
    /// says none.
    there: Right = .none,
    /// What this host asked for and has not been told yet.
    asked: Right = .none,
    /// Home keeps a request of the other host's until its own is answered.
    parked: bool = false,
    /// A walker here may have marked the page since its bytes came or went.
    walked: bool = false,
    /// Away: written since home last had its bytes, with the page or, where the
    /// memory settles, at the last settlement.
    changed: bool = false,
    /// Away: home has asked for the page, and is answered with what away `keeps`
    /// of it once the next settlement is whole, which is to be soon.
    owed: bool = false,
    keeps: Right = .none,
    /// Away: it stays open to writes when the memory settles (`Settles`).
    open: bool = false,
    /// Away: the settlement under way has the page as it is now, and it is not copied
    /// yet. Whoever writes it copies it first.
    cut: bool = false,
    /// Away: home had asked for the page before the settlement under way began, and
    /// gets it at its end. No program here writes it any more: home would wait for
    /// one more settlement each time.
    leaves: bool = false,
    unused: u1 = 0,

    pub const at_home: Page = .{ .here = .write };
    pub const away_at_first: Page = .{};
};

pub const Kind = enum(u8) {
    /// Away asks home for a right.
    ask = 1,
    /// Home answers with what away may do from now on: one for each `ask`.
    give = 2,
    /// Home has away keep no more than a right.
    take = 3,
    /// Away has kept no more than a right, as it was asked; or, of a page it was only
    /// asked for if it does not use it, what it had.
    left = 4,
    /// Away gives a page back of itself, when the machine stops straddling.
    back = 5,
    /// Home gives a right nobody asked for, to a page beside one asked for.
    beside = 6,
    /// Away settles: the page's bytes as they are now, which home keeps apart
    /// until the settlement is whole. Who may use the page stays as it is.
    settled = 7,
    /// As `take`, of a page beside one that is taken: only if away does not use it.
    spare = 8,
};

/// What of a page goes with a message.
pub const Content = enum(u2) {
    nothing = 0,
    /// Its bytes: they become the receiver's.
    bytes = 1,
    /// Its bytes, of which the receiver, whose own are as new, takes the marks.
    marks = 2,
};

/// A message about one page.
pub const Message = struct {
    kind: Kind,
    right: Right,
    content: Content = .nothing,
};

pub const Unmap = enum { nothing, writes, everything };

/// What a host does about one page, in this order.
pub const Step = struct {
    /// Take the page out of every mapping, or its writes alone, before
    /// anything is sent.
    unmap: Unmap = .nothing,
    /// What came with the message becomes the page's bytes, or marks them.
    take: Content = .nothing,
    page: Page,
    send: ?Message = null,
    /// Those who wait for the page look again.
    wake: bool = false,
    /// The message cannot be answered before this host's own request is: it is
    /// kept, and arrives again once `unpark` says so.
    park: bool = false,
    unpark: bool = false,
};

/// What a host does so that it may use the page as `wanted`: nothing (null)
/// when it may already; otherwise it waits, having asked first unless it had.
pub fn need(side: Side, page: Page, wanted: Right) ?Step {
    if (page.here.covers(wanted)) return if (page.leaves and wanted == .write) .{ .page = page } else null;
    if (page.asked != .none) return .{ .page = page };
    var next = page;
    next.asked = wanted;
    return .{ .page = next, .send = switch (side) {
        .home => .{ .kind = .take, .right = if (wanted == .write) .none else .read },
        .away => .{ .kind = .ask, .right = wanted },
    } };
}

/// What a host knows once it lets a walker at a page it may read.
pub fn letWalk(page: Page) Page {
    var next = page;
    next.walked = true;
    return next;
}

/// What away does as it lets a program write the page, which it may: one of the
/// settlement under way, where the memory settles, is copied first.
pub fn letWrite(page: Page) Step {
    var step = copy(page) orelse Step{ .page = page };
    step.page.changed = true;
    return step;
}

/// What becomes of a page away changed, when it settles.
pub const Settles = enum {
    /// It is protected, so that the next write to it is noticed.
    closed,
    /// It is one that changes all the time: it stays writable, and is taken for
    /// changed at once. Noticing each first write costs more than its bytes. Never
    /// one that home has asked for, which is to go as home then knows it.
    open,
};

/// What goes with a page this host gives up, or gives a share of, to one who
/// has its bytes already or not. Whoever wrote it has all its marks.
fn going(page: Page, has: bool) Content {
    if (!has) return .bytes;
    return if (page.walked) .marks else .nothing;
}

/// Whether and how the memory settles, as away looks at a page home asks for.
pub const Settling = enum {
    /// It does not: what goes home is home's at once, and lost with away.
    never,
    /// It does, and the page may go when home has its bytes.
    between,
    /// A settlement is under way: what home does not know to be whole yet is not
    /// taken for known.
    now,
};

/// What a host does with a message that arrived. An `ask` or a `take` may be
/// left for later as long as its receiver likes.
pub fn arrived(page: Page, message: Message, settling: Settling) Step {
    var next = page;
    switch (message.kind) {
        .ask => {
            if (page.asked != .none) {
                next.parked = true;
                return .{ .page = next, .park = true };
            }
            // It was given meanwhile, beside another page: away has it already.
            if (page.there.covers(message.right)) return .{ .page = page, .send = .{ .kind = .give, .right = page.there } };
            return give(page, message.right, .give);
        },
        .left => {
            next.there = message.right;
            next.here = switch (message.right) {
                .none => .write,
                .read => .read,
                // Away uses it, and has it as before.
                .write => .none,
            };
            next.asked = .none;
            next.parked = false;
            return .{ .take = message.content, .page = next, .wake = true, .unpark = page.parked };
        },
        .back => {
            next.there = .none;
            next.here = .write;
            return .{ .take = message.content, .page = next, .wake = true };
        },
        .give => {
            next.here = message.right;
            next.asked = .none;
            return .{ .take = message.content, .page = next, .wake = true };
        },
        .beside => {
            next.here = message.right;
            return .{ .take = message.content, .page = next, .wake = true };
        },
        .take => {
            if (page.here == .write and settling != .never and (page.changed or settling == .now)) {
                next.owed = true;
                next.keeps = message.right;
                return .{ .page = next };
            }
            const kept: Right = if (page.here.covers(message.right)) message.right else page.here;
            next.here = kept;
            if (kept == .none) next.walked = false;
            if (kept != .write) next.changed = false;
            return .{
                .unmap = if (kept == page.here) .nothing else if (kept == .none) .everything else .writes,
                .page = next,
                .send = .{
                    .kind = .left,
                    .right = kept,
                    .content = switch (page.here) {
                        .none => .nothing,
                        .read => if (kept == .none) going(page, true) else .nothing,
                        // Home has the bytes of a page that settled, or that away never wrote.
                        .write => going(page, !page.changed),
                    },
                },
            };
        },
        // Its bytes are kept apart by home until the settlement is whole.
        .settled => return .{ .page = page },
        .spare => return if (settling == .now or page.changed) keep(page) else arrived(page, .{ .kind = .take, .right = message.right }, settling),
    }
}

/// Away is asked for a page if it does not use it, and it does: all stays as it is.
pub fn keep(page: Page) Step {
    return .{ .page = page, .send = .{ .kind = .left, .right = page.here } };
}

/// Away begins to settle, none of its processors running: a page it changed is of
/// this settlement as it is now, and is copied later. Null for one it has not
/// changed. Not for one that is open, or is to be: that one `settle`s now.
pub fn cut(page: Page) ?Step {
    if (!page.changed) return null;
    var next = page;
    next.changed = false;
    next.cut = true;
    next.leaves = page.owed;
    return .{ .unmap = .writes, .page = next };
}

/// A page of the settlement under way is copied, and the copy sent. Null when it is
/// already, or is none of it.
pub fn copy(page: Page) ?Step {
    if (!page.cut) return null;
    var next = page;
    next.cut = false;
    return .{ .page = next, .send = .{ .kind = .settled, .right = page.here, .content = .bytes } };
}

/// As `cut` and `copy` at once, while none of its processors runs.
pub fn settle(page: Page, becomes: Settles) ?Step {
    if (!page.changed) return null;
    var next = page;
    next.open = becomes == .open and !page.owed;
    next.changed = next.open;
    next.leaves = page.owed;
    return .{
        .unmap = if (next.open) .nothing else .writes,
        .page = next,
        .send = .{ .kind = .settled, .right = page.here, .content = .bytes },
    };
}

/// Away has said that all is settled: it answers what home asked for before.
/// Null for a page home did not ask for.
pub fn answerOwed(page: Page) ?Step {
    if (!page.owed) return null;
    var next = page;
    next.owed = false;
    next.keeps = .none;
    next.leaves = false;
    var step = arrived(next, .{ .kind = .take, .right = page.keeps }, .between);
    // Whoever waited to write it asks for it again.
    step.wake = page.leaves;
    return step;
}

/// Home gives away `right` to a page it waits for nothing of itself: as the
/// answer to an `ask`, or `beside` another page's when away has less of it.
pub fn give(page: Page, right: Right, kind: Kind) Step {
    var next = page;
    next.there = right;
    next.here = if (right == .write) .none else .read;
    if (right == .write) next.walked = false;
    return .{
        .unmap = if (next.here == page.here) .nothing else if (right == .write) .everything else .writes,
        .page = next,
        // One that reads the page has its bytes already.
        .send = .{ .kind = kind, .right = right, .content = going(page, page.there != .none) },
    };
}

/// Away gives a page back of itself: null when it has nothing to give. Never
/// while it waits for an answer about the page (`asked`): the answer may say it
/// has what it has just given back, and both would write the page. Where the
/// memory `settles`, only once it has: home has the bytes then.
pub fn giveBack(page: Page, settles: bool) ?Step {
    if (page.here == .none or page.asked != .none or (settles and page.changed) or page.cut or page.owed) return null;
    var next = page;
    next.here = .none;
    next.walked = false;
    next.changed = false;
    const content = going(page, !page.changed);
    return .{
        .unmap = .everything,
        .page = next,
        // What away only read, home has: it is dropped unsaid.
        .send = if (content == .nothing and page.here == .read) null else .{ .kind = .back, .right = .none, .content = content },
    };
}

// ---------------------------------------------------------------------------

const std = @import("std");

/// Two hosts, one page, and all that is on its way between them. Each write
/// makes a new version of the page, by a program on either host; a copy of the
/// page is of one version, and marked when it has the mark a walker made since.
/// The check is that whoever may read has the last version and whoever may write
/// the mark too, whatever order things happen in; and, where the memory settles,
/// that home has at every moment the version it would go on with if away were lost
/// then: the last that home wrote, or that away wrote and home knows to be settled.
/// A processor asks for nothing while it has the page mapped: what each host has
/// mapped is part of the world, and never more than the host may do.
const World = struct {
    const room = 8;
    /// The kind of the word that a settlement is whole, which is about no page.
    const whole = 0x7f;
    const Sent = struct {
        kind: u8 = 0,
        right: u8 = 0,
        content: u8 = 0,
        marked: bool = false,
        /// The version of the bytes, 0 for none. Of a settlement's word: the
        /// page's when away settled, if it was away's to write.
        version: u8 = 0,
    };
    const Queue = struct {
        items: [room]Sent = @splat(.{}),
        length: u8 = 0,

        fn push(queue: *Queue, sent: Sent) !void {
            if (queue.length == room) return error.TooManyMessages;
            queue.items[queue.length] = sent;
            queue.length += 1;
        }

        fn remove(queue: *Queue, at: usize) Sent {
            const taken = queue.items[at];
            for (at..queue.length - 1) |index| queue.items[index] = queue.items[index + 1];
            queue.length -= 1;
            queue.items[queue.length] = .{};
            return taken;
        }
    };

    home: u16 = @bitCast(Page.at_home),
    away: u16 = @bitCast(Page.away_at_first),
    /// The page's last version, the one of each host's copy, and the one the
    /// machine has if away is lost now.
    last: u8 = 1,
    home_has: u8 = 1,
    away_has: u8 = 0,
    kept: u8 = 1,
    /// Whether a walker has made a mark since the last write, and who has it.
    marked: bool = false,
    home_marked: bool = false,
    away_marked: bool = false,
    /// What the processors of each host do with the page without a fault, and
    /// whether its walkers go by it so.
    home_maps: Right = .none,
    away_maps: Right = .none,
    home_walks: bool = false,
    away_walks: bool = false,
    /// Away is in the middle of a settlement, its processors running again, and what
    /// the page was when it began, if it was away's to write.
    settling: bool = false,
    settled: u8 = 0,
    /// Home had asked for the page before the settlement began: it goes at its end.
    goes: bool = false,
    /// On their way, in the order they were sent.
    to_away: Queue = .{},
    to_home: Queue = .{},
    /// Arrived, and left for later by their receiver.
    late_home: Queue = .{},
    late_away: Queue = .{},
    /// Kept by home until its own request is answered, or the settlement is whole.
    parked: Queue = .{},
    apart: Queue = .{},

    fn page(world: *const World, side: Side) Page {
        return @bitCast(if (side == .home) world.home else world.away);
    }

    fn queues(world: *World) [6]*Queue {
        return .{ &world.to_away, &world.to_home, &world.late_home, &world.late_away, &world.parked, &world.apart };
    }

    fn step(world: *World, side: Side, taken: Step, sent: ?Sent) !void {
        const state = if (side == .home) &world.home else &world.away;
        const has = if (side == .home) &world.home_has else &world.away_has;
        const mark = if (side == .home) &world.home_marked else &world.away_marked;
        const had = has.*;
        const was_marked = mark.*;
        const maps = if (side == .home) &world.home_maps else &world.away_maps;
        switch (taken.unmap) {
            .nothing => {},
            .writes => if (maps.* == .write) {
                maps.* = .read;
            },
            .everything => {
                maps.* = .none;
                (if (side == .home) &world.home_walks else &world.away_walks).* = false;
            },
        }
        switch (taken.take) {
            .nothing => {},
            .bytes => {
                has.* = sent.?.version;
                mark.* = sent.?.marked;
            },
            // Marks are only of use to who has the same page.
            .marks => if (sent.?.version == has.*) {
                mark.* = mark.* or sent.?.marked;
            } else return error.MarksOfAnotherPage,
        }
        state.* = @bitCast(taken.page);
        if (taken.send) |message| {
            const queue = if (side == .home) &world.to_away else &world.to_home;
            try queue.push(.{
                .kind = @backingInt(message.kind),
                .right = @backingInt(message.right),
                .content = @backingInt(message.content),
                .version = if (message.content == .nothing) 0 else had,
                .marked = message.content != .nothing and was_marked,
            });
        }
        if (taken.park) try world.parked.push(sent.?);
        if (taken.unpark) while (world.parked.length != 0) try world.late_home.push(world.parked.remove(0));
    }

    fn receive(world: *World, side: Side, sent: Sent, settles: bool) !void {
        if (sent.kind == whole) {
            while (world.apart.length != 0) {
                const settled = world.apart.remove(0);
                world.home_has = settled.version;
                world.home_marked = settled.marked;
            }
            if (sent.version != 0) world.kept = sent.version;
            return;
        }
        const message: Message = .{ .kind = @fromBackingInt(@intCast(sent.kind)), .right = @fromBackingInt(@intCast(sent.right)), .content = @fromBackingInt(@intCast(sent.content)) };
        if (message.kind == .settled) try world.apart.push(sent);
        const settling: Settling = if (!settles) .never else if (world.settling) .now else .between;
        const was_marked = world.home_marked;
        try world.step(side, arrived(world.page(side), message, settling), sent);
        // A page that settled comes home with no bytes, and its marks beside them.
        if (settles and side == .home and message.kind == .left) world.home_marked = world.home_marked or was_marked;
    }

    /// A walker on `side` marks the page: it may read it, or goes by it already.
    fn walkOver(world: *World, side: Side) void {
        const walks = if (side == .home) &world.home_walks else &world.away_walks;
        if (!walks.*) {
            const state = if (side == .home) &world.home else &world.away;
            state.* = @bitCast(letWalk(world.page(side)));
            walks.* = true;
        }
        world.marked = true;
        (if (side == .home) &world.home_marked else &world.away_marked).* = true;
    }

    /// A program on `side`, or the host itself, reaches for the page, by a fault
    /// unless it has it mapped, and writes it, marks and all.
    fn use(world: *World, side: Side, wanted: Right, settles: bool) !void {
        const maps = if (side == .home) &world.home_maps else &world.away_maps;
        const faults = !maps.covers(wanted);
        if (faults) if (need(side, world.page(side), wanted)) |waits| return world.step(side, waits, null);
        if (faults) maps.* = wanted;
        if (wanted != .write) return;
        if (faults and side == .away) try world.step(.away, letWrite(world.page(.away)), null);
        world.last = 1 + std.mem.max(u8, &.{ world.last, world.home_has, world.away_has, world.kept });
        if (side == .home) {
            world.home_has = world.last;
            world.kept = world.last;
        } else {
            world.away_has = world.last;
            if (!settles) world.kept = world.last;
        }
        world.marked = false;
        world.home_marked = false;
        world.away_marked = false;
        for (world.queues()) |queue| for (queue.items[0..queue.length]) |*sent| {
            sent.marked = false;
        };
    }

    /// Away begins to settle: what it does about the page if it changed.
    fn beginToSettle(world: *World, becomes: Settles) !void {
        world.settling = true;
        world.goes = world.page(.away).owed;
        world.settled = if (world.page(.away).here == .write) world.away_has else 0;
        const page_now = world.page(.away);
        const begun = if (becomes == .closed and !page_now.open) cut(page_now) else settle(page_now, becomes);
        if (begun) |settled| try world.step(.away, settled, null);
    }

    /// Away says the settlement is whole, all of it copied, then answers what it owes.
    fn endOfSettling(world: *World) !void {
        try world.to_home.push(.{ .kind = whole, .version = world.settled });
        world.settling = false;
        world.settled = 0;
        if (answerOwed(world.page(.away))) |answer| try world.step(.away, answer, null);
        if (world.goes and world.page(.away).owed) return error.AwayOwesForEver;
        world.goes = false;
    }

    /// The same world, its versions counted from 1 in the order they were written:
    /// how many writes there ever were is of no matter to what may happen next.
    fn counted(world: World) World {
        var next = world;
        var used: [256]bool = @splat(false);
        for ([_]u8{ world.last, world.home_has, world.away_has, world.kept, world.settled }) |version| used[version] = true;
        for (next.queues()) |queue| for (queue.items[0..queue.length]) |sent| {
            used[sent.version] = true;
        };
        var names: [256]u8 = @splat(0);
        var name: u8 = 0;
        for (used[1..], 1..) |is_used, version| if (is_used) {
            name += 1;
            names[version] = name;
        };
        for ([_]*u8{ &next.last, &next.home_has, &next.away_has, &next.kept, &next.settled }) |version| version.* = names[version.*];
        for (next.queues()) |queue| for (queue.items[0..queue.length]) |*sent| {
            sent.version = names[sent.version];
        };
        return next;
    }

    fn check(world: *const World, settles: bool) !void {
        const home = world.page(.home);
        const away = world.page(.away);
        if (home.here == .write and away.here != .none) return error.OneWritesWhatTheOtherReads;
        if (away.here == .write and home.here != .none) return error.OneWritesWhatTheOtherReads;
        if (!home.here.covers(world.home_maps) or !away.here.covers(world.away_maps)) return error.MappedAsItMayNotBe;
        if ((home.here == .none and world.home_walks) or (away.here == .none and world.away_walks)) return error.WalkedAsItMayNotBe;
        if (home.here != .none and world.home_has != world.last) return error.HomeReadsAStalePage;
        if (away.here != .none and world.away_has != world.last) return error.AwayReadsAStalePage;
        if (home.here == .write and world.home_marked != world.marked) return error.HomeWritesWithoutTheMarks;
        if (away.here == .write and world.away_marked != world.marked) return error.AwayWritesWithoutTheMarks;
        if (settles and world.home_has != world.kept) return error.HomeCouldNotGoOnAlone;
        if (world.isQuiet() and home.there != away.here) return error.HomeAccountsWrongly;
        const still = world.onTheirWay() == 0 and !world.settling and !away.owed;
        if (still and (home.asked != .none or away.asked != .none)) return error.OneWaitsForNothing;
    }

    fn onTheirWay(world: *const World) u32 {
        return @as(u32, world.to_away.length) + world.to_home.length + world.late_home.length + world.late_away.length + world.parked.length;
    }

    /// Whether nothing is left to happen but by a host's own wish.
    fn isQuiet(world: *const World) bool {
        return world.page(.home).asked == .none and world.page(.away).asked == .none and
            !world.settling and !world.page(.away).owed and world.onTheirWay() == 0;
    }
};

const Walk = struct {
    allocator: std.mem.Allocator,
    settles: bool,
    seen: std.AutoHashMapUnmanaged(World, u32) = .empty,
    worlds: std.ArrayListUnmanaged(World) = .empty,
    edges: std.ArrayListUnmanaged([2]u32) = .empty,

    fn end(walk: *Walk) void {
        walk.seen.deinit(walk.allocator);
        walk.worlds.deinit(walk.allocator);
        walk.edges.deinit(walk.allocator);
    }

    /// The steps to a wrong state, from the last back to the first.
    fn say(walk: *const Walk, from: u32, wrong: World) void {
        std.debug.print("\n{any}\n", .{wrong});
        var state = from;
        while (true) {
            const world = walk.worlds.items[state];
            std.debug.print("  home {any}\n  away {any}\n    last {} home {} away {} kept {} settling {}\n", .{ world.page(.home), world.page(.away), world.last, world.home_has, world.away_has, world.kept, world.settling });
            for (world.to_away.items[0..world.to_away.length]) |sent| std.debug.print("      to away: {any}\n", .{sent});
            for (world.to_home.items[0..world.to_home.length]) |sent| std.debug.print("      to home: {any}\n", .{sent});
            if (state == 0) return;
            for (walk.edges.items) |edge| if (edge[1] == state) {
                state = edge[0];
                break;
            };
        }
    }

    fn reach(walk: *Walk, from: u32, reached: World) !void {
        const world = reached.counted();
        world.check(walk.settles) catch |wrong| {
            walk.say(from, world);
            return wrong;
        };
        const found = try walk.seen.getOrPut(walk.allocator, world);
        if (!found.found_existing) {
            found.value_ptr.* = @intCast(walk.worlds.items.len);
            try walk.worlds.append(walk.allocator, world);
        }
        try walk.edges.append(walk.allocator, .{ from, found.value_ptr.* });
    }
};

/// Every state the two hosts can reach, walked breadth first: `count` of them,
/// and whether each can come to rest.
fn walkEvery(allocator: std.mem.Allocator, how: struct { settles: bool = false, returning: bool = false }) !struct { states: usize, steps: usize } {
    var walk: Walk = .{ .allocator = allocator, .settles = how.settles };
    defer walk.end();
    try walk.worlds.append(allocator, .{});
    try walk.seen.put(allocator, .{}, 0);

    var at: u32 = 0;
    while (at < walk.worlds.items.len) : (at += 1) {
        const world = walk.worlds.items[at];
        for ([_]Side{ .home, .away }) |side| {
            // A processor there reads or writes the page.
            for ([_]Right{ .read, .write }) |wanted| {
                var next = world;
                try next.use(side, wanted, how.settles);
                try walk.reach(at, next);
            }
            // A walker there goes by the page.
            const walks = if (side == .home) world.home_walks else world.away_walks;
            if (walks or need(side, world.page(side), .read) == null) {
                var next = world;
                next.walkOver(side);
                try walk.reach(at, next);
            }
            // The next message arrives, and is answered or left for later.
            const coming = if (side == .home) &world.to_home else &world.to_away;
            if (coming.length != 0) {
                var next = world;
                const sent = (if (side == .home) &next.to_home else &next.to_away).remove(0);
                if (sent.kind == @backingInt(Kind.ask) or sent.kind == @backingInt(Kind.take) or sent.kind == @backingInt(Kind.spare)) {
                    var later = next;
                    try (if (side == .home) &later.late_home else &later.late_away).push(sent);
                    try walk.reach(at, later);
                }
                if (sent.kind == @backingInt(Kind.spare)) {
                    // Away uses it, or not: it says.
                    var used = next;
                    try used.step(.away, keep(used.page(.away)), null);
                    try walk.reach(at, used);
                }
                try next.receive(side, sent, how.settles);
                try walk.reach(at, next);
            }
            // An ask goes by a connection of its own: it may overtake all that was said
            // about the page before. That it may fall behind is as if left for later. But
            // once away gives pages back of itself, it asks behind them: home would say
            // that away has the page already.
            if (side == .home) for (0..coming.length) |index| {
                if (coming.items[index].kind == @backingInt(Kind.back)) break;
                if (index == 0 or coming.items[index].kind != @backingInt(Kind.ask)) continue;
                var next = world;
                const sent = next.to_home.remove(index);
                try next.receive(side, sent, how.settles);
                try walk.reach(at, next);
            };
            // One left for later is answered, in any order.
            const late = if (side == .home) &world.late_home else &world.late_away;
            for (0..late.length) |index| {
                var next = world;
                const sent = (if (side == .home) &next.late_home else &next.late_away).remove(index);
                if (sent.kind == @backingInt(Kind.spare)) {
                    var used = next;
                    try used.step(.away, keep(used.page(.away)), null);
                    try walk.reach(at, used);
                }
                try next.receive(side, sent, how.settles);
                try walk.reach(at, next);
            }
        }
        // Away settles, when it has changed the page or for another one's sake: a
        // second settlement begins only once home has heard of the first.
        if (how.settles) {
            var next = world;
            if (copy(world.page(.away))) |copied| {
                try next.step(.away, copied, null);
                try walk.reach(at, next);
            } else if (world.settling) {
                try next.endOfSettling();
                try walk.reach(at, next);
            } else if (!isOnItsWay(&world, World.whole)) for ([_]Settles{ .closed, .open }) |becomes| {
                next = world;
                try next.beginToSettle(becomes);
                try walk.reach(at, next);
            };
        }
        // Home asks for the page if away does not use it, beside another it needs.
        const home = world.page(.home);
        if (need(.home, home, .write)) |asks| if (home.asked == .none and home.here == .none) {
            var next = world;
            var step = asks;
            step.send.?.kind = .spare;
            try next.step(.home, step, null);
            try walk.reach(at, next);
        };
        // Home gives a page nobody asked for, beside one that was: or more of one.
        if (home.asked == .none) for ([_]Right{ .read, .write }) |right| {
            if (home.there.covers(right)) continue;
            // Not more of one while away gives pages back: before that begins, home stops
            // giving any beside, and says so on every link after the last (`flushing`).
            if (how.returning and home.there != .none) continue;
            var next = world;
            try next.step(.home, give(home, right, .beside), null);
            try walk.reach(at, next);
        };
        if (how.returning) if (giveBack(world.page(.away), how.settles)) |back| {
            var next = world;
            try next.step(.away, back, null);
            // Only what away read is dropped unsaid, once none of the machine runs
            // there: home closes its account at the end.
            if (back.send == null) continue;
            try walk.reach(at, next);
        };
    }
    try comesToRest(allocator, walk.worlds.items, walk.edges.items);
    return .{ .states = walk.worlds.items.len, .steps = walk.edges.items.len };
}

fn isOnItsWay(world: *const World, kind: u8) bool {
    for (world.to_home.items[0..world.to_home.length]) |sent| if (sent.kind == kind) return true;
    return false;
}

/// Whatever happened, the hosts can always come to rest: walks back from the
/// states at rest, and finds every state.
fn comesToRest(allocator: std.mem.Allocator, worlds: []const World, edges: []const [2]u32) !void {
    const rests = try allocator.alloc(bool, worlds.len);
    defer allocator.free(rests);
    for (worlds, rests) |*world, *rest| rest.* = world.isQuiet();
    var changed = true;
    while (changed) {
        changed = false;
        var index = edges.len;
        while (index > 0) {
            index -= 1;
            const edge = edges[index];
            if (rests[edge[1]] and !rests[edge[0]]) {
                rests[edge[0]] = true;
                changed = true;
            }
        }
    }
    for (rests) |rest| if (!rest) return error.NeverComesToRest;
}

test "in every state two hosts can reach, whoever may read a page has its last write, and none waits for nothing" {
    const walked = try walkEvery(std.testing.allocator, .{});
    std.debug.print("protocol: {} states, {} steps\n", .{ walked.states, walked.steps });
    try std.testing.expect(walked.states > 100);
}

test "the same holds while the other host gives pages back" {
    const walked = try walkEvery(std.testing.allocator, .{ .returning = true });
    std.debug.print("protocol, giving back: {} states, {} steps\n", .{ walked.states, walked.steps });
}

test "where the memory settles, the same holds, and home could go on alone from every one of the states" {
    const walked = try walkEvery(std.testing.allocator, .{ .settles = true });
    std.debug.print("protocol, settling: {} states, {} steps\n", .{ walked.states, walked.steps });
}
