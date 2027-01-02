//! A memory that lies on two hosts while its machine straddles them: what
//! protocol.zig says is to be done with a page, done.
//!
//! Every page's state is changed under its bucket's lock, which a fault holds
//! while it maps the page: a page is thus never mapped as its state no longer
//! allows. Nothing waits for the other host with that lock held, and what is
//! sent about a page is put on its link in the lock, so that the other host
//! hears of the page's changes in the order they were made.
//!
//! At home a memory may have several links, each to a host that knows of home alone. A page has
//! one bucket, whichever link it is looked at for, and so all of its accounts change under one lock.

const kernel = @import("kernel.zig");
const protocol = @import("protocol.zig");
const Chain = @import("Chain.zig");
const Keeping = @import("Keeping.zig");
const Layer = @import("Layer.zig");
const Memory = @import("Memory.zig");
const Region = @import("Region.zig");

const E = kernel.E;
const Link = kernel.straddle.Straddle;
const Teller = kernel.straddle.Teller;

/// A page of a straddling memory, found, with its bucket held.
const Place = struct {
    link: *Link,
    region: *Region,
    /// Where the page is in the memory, by which both hosts name it.
    offset: u64,
    /// Where it is in its region.
    index: u64,

    fn state(place: Place) *protocol.Page {
        return @ptrCast(&kernel.straddle.states(place.link)[place.offset]);
    }

    fn seen(place: Place) *Keeping.Seen {
        return &kernel.straddle.seen(place.link)[place.offset];
    }

    fn group(place: Place) *Keeping.Group {
        return &kernel.straddle.groups(place.link)[place.offset / 64];
    }

    /// The same page as home accounts for it with each of the others.
    fn others(place: Place) Others {
        const memory = place.region.memory orelse return .{ .at = null, .place = place };
        return .{ .at = @atomicLoad(?*Link, &memory.straddle, .acquire), .place = place };
    }

    /// Whether home has the page from all the others so that it can give it this one.
    fn isFree(place: Place, right: protocol.Right) bool {
        var all = place.others();
        while (all.next()) |other| if (!protocol.isFree(other.state().*, right)) return false;
        return true;
    }

    /// A host asks for the page: when it was fetched with another, by or for the other
    /// host, its group is not one that goes together.
    fn judge(place: Place, now: Keeping.Clock) void {
        if (Keeping.wasWrong(place.seen().*, now)) place.group().* = Keeping.wrong(place.group().*, now);
    }

    /// Another page of the 64 that are locked, and go by one link, together:
    /// null when the region has no such page.
    fn another(place: Place, which: u6) ?Place {
        const first = place.offset & ~@as(u64, 63);
        const index = (place.index + first + which) -% place.offset;
        if (index >= place.region.pages) return null;
        return .{ .link = place.link, .region = place.region, .offset = first + which, .index = index };
    }

    /// Which of those 64 it is.
    fn slot(place: Place) u6 {
        return @intCast(place.offset & 63);
    }

    /// For how long still the page stays, whoever wants it: 0 when it may go.
    fn keeps(place: Place) u32 {
        const page = place.state().*;
        if (page.here == .none or page.asked != .none) return 0;
        const found = place.seen().*;
        const user = kernel.straddle.users(place.link)[found.user];
        return Keeping.keeps(found, user, kernel.straddle.now(), kernel.straddle.holdUs(place.link), sideOf(place.link) == .home);
    }

    /// The same whichever of the others it came from: a processor at home that waited for the
    /// page to come from one of them has it before another does.
    fn keepsFromAll(place: Place) u32 {
        var most = place.keeps();
        var all = place.others();
        while (all.next()) |other| most = @max(most, other.keeps());
        return most;
    }

    /// What is asked of this page by a message about `place`.
    fn isAsked(near: Place, place: Place, asked: protocol.Message, sweeps: bool) protocol.Message {
        if (near.offset == place.offset or sweeps) return asked;
        return .{ .kind = .spare, .right = asked.right };
    }

    /// What away does with it. A page it was never asked for, and came all the same, it
    /// does not use until its mark goes.
    fn answers(place: Place, message: protocol.Message, settling: protocol.Settling) protocol.Step {
        const page = place.state().*;
        if (message.kind == .spare and !place.seen().marks.beside) return protocol.keep(page);
        return protocol.arrived(page, message, settling);
    }

    /// Whether a device is at work in the page: asked once nothing maps it as it
    /// did, so that whoever began through a mapping is seen.
    fn isPinned(place: Place) bool {
        const chain = @atomicLoad(*Chain, &place.region.chain, .acquire);
        return switch (chain.inMemory(place.index)) {
            .page => |found| kernel.page.isPinned(found),
            else => false,
        };
    }

    /// The page's own memory here, held for the caller, or null for zeros.
    fn held(place: Place) Layer.Error!?*kernel.Page {
        const chain = @atomicLoad(*Chain, &place.region.chain, .acquire);
        const page = (try chain.below(place.index, chain.depth)) orelse return null;
        if (page == kernel.page.zero()) return null;
        kernel.page.get(page);
        return page;
    }

    /// The page is as home has it: what it is now is kept, to tell what changes in it.
    fn keep(place: Place) void {
        const page = (place.held() catch return) orelse return;
        defer kernel.page.put(page);
        kernel.straddle.same(place.link, place.offset, page);
    }

    /// Takes the page out of the mappings as `unmap` says. Under the bucket.
    fn unmap(place: Place, what: protocol.Unmap) void {
        switch (what) {
            .nothing => {},
            .everything => place.region.zapOne(place.index, place.state().walked),
            .writes => place.region.protectRun(place.index, 1),
        }
    }

    /// The page's bytes are what came, null for zeros.
    fn install(place: Place, own: *Layer, came: ?*kernel.Page) Layer.Error!void {
        // Zeros in a region with nothing below are no page at all: one held as zeros would
        // be looked for in every mapping before it is first written.
        if (came == null and @atomicLoad(*Chain, &place.region.chain, .acquire).depth == 1) {
            if (kernel.store.take(own.store, place.index)) |page| kernel.page.put(page);
            return place.region.markReleased(place.index);
        }
        // The store takes over the reference it is given.
        if (came) |page| kernel.page.get(page);
        if (kernel.store.set(own.store, place.index, came orelse kernel.page.zero()) != 0) {
            if (came) |page| kernel.page.put(page);
            return error.OutOfMemory;
        }
        place.region.markReleased(place.index);
    }

    /// The page takes the marks of the other host's copy of it: in the region's
    /// own layer, as any write.
    fn mark(place: Place, came: *kernel.Page) Layer.Error!void {
        const Unmapping = struct {
            place: Place,

            pub fn before(unmapping: @This()) void {
                unmapping.place.unmap(.everything);
            }
        };
        const chain = @atomicLoad(*Chain, &place.region.chain, .acquire);
        const own = try chain.owned(place.index, Unmapping{ .place = place });
        if (own.displaced != null) place.unmap(.everything);
        place.region.markWritten(place.index);
        kernel.page.mark(own.page, came);
    }

    /// Does `step`, but for its waiting, and for its unmapping where that is done
    /// already: `came` is what arrived with the message it answers, null for zeros.
    fn do(place: Place, step: protocol.Step, came: ?*kernel.Page, how: struct { unmapped: bool = false, also: u64 = 0, sweeps: bool = false }) Layer.Error!void {
        // Found before anything is given up, so that a page that cannot be read
        // is still this host's; its bytes are only looked at once nothing here
        // writes them any more.
        const content: protocol.Content = if (step.send) |message| message.content else .nothing;
        var going = if (content == .nothing) null else try place.held();
        if (!how.unmapped) place.unmap(step.unmap);
        if (going) |page| if (content == .bytes and kernel.page.isZero(page)) {
            kernel.page.put(page);
            going = null;
        };
        const own = @atomicLoad(*Chain, &place.region.chain, .acquire).top();
        const taken = switch (step.take) {
            .nothing => {},
            .bytes => place.install(own, came),
            .marks => if (came) |page| place.mark(page) else {},
        };
        switch (step.take) {
            .nothing => {},
            .bytes => place.seen().marks.differs = false,
            .marks => {
                place.seen().marks.differs = true;
                // Home's copy has marks now that those who read the page beside do not have.
                var all = place.others();
                while (all.next()) |other| if (other.state().there != .none) {
                    other.state().* = protocol.letWalk(other.state().*);
                };
            },
        }
        taken catch |failure| {
            if (going) |page| kernel.page.put(page);
            return failure;
        };
        const seen_now = place.seen();
        const was = place.state().here;
        const now = kernel.straddle.now();
        const beside = if (step.send) |message| message.kind == .beside else false;
        if (!was.covers(step.page.here)) {
            seen_now.* = Keeping.came(seen_now.*, now, was != .none);
        } else if (!step.page.here.covers(was)) seen_now.* = Keeping.gone(seen_now.*, now, beside);
        switch (sideOf(place.link)) {
            .away => if (was == .write and step.page.here != .write) kernel.straddle.forget(place.link, place.offset),
            .home => if (step.page.there == .write and place.state().there != .write) kernel.straddle.unsum(place.link, place.offset),
        }
        @atomicStore(u16, @as(*u16, @ptrCast(place.state())), @bitCast(step.page), .release);
        if (step.send) |message| {
            const kind = if (how.sweeps) sweep else @backingInt(message.kind);
            const also = if (protocol.followsSettled(message)) kernel.straddle.toldIn(place.link, place.offset) else how.also;
            kernel.straddle.send(place.link, place.offset, kind, @backingInt(message.right), @backingInt(if (going == null and message.content == .marks) .nothing else message.content), also, going);
        }
        // Away keeps no memory for what it no longer has. Home keeps its page: the
        // machine's memory there is its own.
        if (step.unmap == .everything and sideOf(place.link) == .away) {
            if (kernel.store.take(own.store, place.index)) |page| kernel.page.put(page);
        }
        if (step.wake) {
            kernel.straddle.wake(place.link, place.offset);
            var all = place.others();
            while (all.next()) |other| if (other.state().waits) {
                other.state().waits = false;
                kernel.straddle.unpark(other.link, other.offset);
            };
        }
        if (step.unpark) kernel.straddle.unpark(place.link, place.offset);
        // Owed anew, or still: a page the host itself wrote to while it settled waits
        // for the next settlement.
        if (step.page.owed) kernel.straddle.owes(place.link, place.offset);
    }

    /// Does `step` of a page that settles, protected already if it is to be. What is
    /// sent is a copy, since the machine writes the page again before it is; of one
    /// that was open, only if it is not what was sent last.
    fn settle(place: Place, step: protocol.Step) Layer.Error!void {
        const was = place.state().*;
        const page = try place.held();
        defer if (page) |found| kernel.page.put(found);
        const last = if (was.open) kernel.straddle.sent(place.link, place.offset) else null;
        const differs = !was.open or if (page) |found| last == null or !kernel.page.isSame(found, last.?) else last != null;
        var copy: ?*kernel.Page = null;
        if (differs) if (page) |found| if (!kernel.page.isZero(found)) {
            copy = kernel.page.new() orelse return error.OutOfMemory;
            kernel.page.copy(copy.?, found);
        };
        if (was.open and !differs) kernel.straddle.unchanged(place.link, place.offset);
        if (differs and step.page.open) {
            kernel.straddle.keepSent(place.link, place.offset, copy);
        } else if (was.open and !step.page.open) kernel.straddle.keepSent(place.link, place.offset, null);
        @atomicStore(u16, @as(*u16, @ptrCast(place.state())), @bitCast(step.page), .release);
        // It is looked at again at the next settlement.
        if (step.page.changed) kernel.straddle.changed(place.link, place.offset);
        defer if (copy) |own| kernel.page.put(own);
        if (differs) kernel.straddle.tellPage(place.link, place.offset, copy, null);
    }

    /// Does `step` of a page that is told for the settlement under way: it is still
    /// what it was when that began, since nothing has written it, or can now. `teller`
    /// has it go with others.
    fn copyNow(place: Place, step: protocol.Step, teller: ?*Teller) Layer.Error!void {
        const page = try place.held();
        defer if (page) |found| kernel.page.put(found);
        @atomicStore(u16, @as(*u16, @ptrCast(place.state())), @bitCast(step.page), .release);
        kernel.straddle.tellPage(place.link, place.offset, page, teller);
    }
};

/// A page by every link of its memory but one.
const Others = struct {
    at: ?*Link,
    place: Place,

    fn next(others: *Others) ?Place {
        while (others.at) |link| {
            others.at = kernel.straddle.next(link);
            if (link == others.place.link) continue;
            var other = others.place;
            other.link = link;
            return other;
        }
        return null;
    }
};

fn sideOf(link: *Link) protocol.Side {
    return if (kernel.straddle.isHome(link)) .home else .away;
}

fn settlingOf(link: *Link) protocol.Settling {
    return @fromBackingInt(@intCast(kernel.straddle.settling(link)));
}

/// Whether a processor here may use the page now, asked without asking for it, by any of the
/// links from `first` on.
pub fn isHere(first: *Link, offset: u64, write: bool) bool {
    var at: ?*Link = first;
    while (at) |link| : (at = kernel.straddle.next(link)) {
        const page: protocol.Page = @bitCast(kernel.straddle.states(link)[offset]);
        if (!page.here.covers(if (write) .write else .read)) return false;
    }
    return true;
}

/// What a fault may do with a page of a straddling memory.
pub const Allowed = union(enum) {
    /// Map it.
    now,
    /// Nothing until the other host that this link leads to has answered: it has been asked.
    later: *Link,
    /// Nothing: the other host is gone, and it had the page.
    never,
};

/// Asks whether a processor here may use the page now, and asks the other host
/// for it when it may not: every other one that has it, by the links from `first` on. A walker
/// may write its marks into a page this host may only read. Under the page's bucket.
pub fn allow(first: *Link, region: *Region, offset: u64, index: u64, write: bool, walker: bool) Allowed {
    var waits: ?*Link = null;
    var at: ?*Link = first;
    while (at) |link| : (at = kernel.straddle.next(link)) switch (allowBy(link, region, offset, index, write, walker)) {
        .now => {},
        .never => return .never,
        // Who faults waits for one of them, and comes back for the others.
        .later => if (waits == null) {
            waits = link;
        } else kernel.straddle.pumpSoon(link, offset),
    };
    return if (waits) |link| .{ .later = link } else .now;
}

fn allowBy(link: *Link, region: *Region, offset: u64, index: u64, write: bool, walker: bool) enum { now, later, never } {
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const page = place.state().*;
    const side = sideOf(link);
    const writes = write and !walker;
    const wanted: protocol.Right = if (writes) .write else .read;
    const seen = place.seen();
    const now = kernel.straddle.now();
    const at = kernel.straddle.user();
    const user = &kernel.straddle.users(link)[at];
    if (page.here.covers(wanted)) {
        if (walker and !page.walked) place.state().* = protocol.letWalk(page);
        if (writes and side == .away) {
            // It goes once the settlement is whole, and is asked for again then.
            if (page.leaves) return if (kernel.straddle.isBroken(link)) .never else .later;
            if (!page.changed) {
                if (!page.walked and !seen.marks.differs) place.keep();
                const step = protocol.letWrite(place.state().*);
                // When its bytes cannot be had the write waits, and tries again.
                if (step.send != null) place.copyNow(step, null) catch return .later else place.state().* = step.page;
                if (settlingOf(link) != .never) kernel.straddle.changed(link, offset);
            }
        }
        seen.* = Keeping.used(seen.*, now, @intCast(at), writes);
        @atomicStore(u32, &user.waits, 0, .monotonic);
        @atomicStore(u32, &user.got, now, .monotonic);
        return .now;
    }
    // Home goes on without the other host where the memory settles, once it has
    // gathered what it knows: until then a fault waits.
    if (kernel.straddle.isBroken(link)) return if (settlingOf(link) != .never and side == .home) .later else .never;
    if (side == .home) place.judge(now);
    seen.* = Keeping.awaited(seen.*, writes and page.here == .read);
    if (@atomicLoad(u32, &user.waits, .monotonic) == 0) @atomicStore(u32, &user.waits, now, .monotonic);
    const asks: protocol.Right = if (!walker and page.here == .none and seen.marks.rewritten) .write else wanted;
    const step = protocol.need(side, page, asks) orelse return .now;
    const beside: Beside = if (step.send) |message| if (message.kind == .take) takeBeside(place, asks) else .{} else .{};
    // Neither an ask nor a take carries a page: nothing here can fail.
    place.do(step, null, .{ .also = beside.which, .sweeps = beside.sweeps }) catch return .never;
    return .later;
}

/// Which others of the 64 pages home asks for with one, a bit for each, and whether away
/// is to give them even if it uses them.
const Beside = struct { which: u64 = 0, sweeps: bool = false };

/// The 64 places around `place`, those after it first: the order in which others
/// come along with it.
const Around = struct {
    place: Place,
    step: u32 = 0,

    fn next(around: *Around) ?Place {
        const at: u32 = around.place.slot();
        while (around.step < 63) {
            around.step += 1;
            // Those after it, then those before it from the nearest down.
            const which = if (at + around.step < 64) at + around.step else 63 - around.step;
            if (around.place.another(@intCast(which))) |found| return found;
        }
        return null;
    }
};

/// Home asks for a page the other host has, and for others around it with one
/// message: the more, the more have come home lately; or, when it went with another,
/// for all that did and were not asked for since. Returns which, a bit for each, home
/// having asked for them.
fn takeBeside(place: Place, wanted: protocol.Right) Beside {
    const now = kernel.straddle.now();
    if (place.seen().marks.beside) return .{ .which = takeWrong(place, wanted) };
    var moved: u32 = 1;
    var around: Around = .{ .place = place };
    while (around.next()) |near| {
        if (near.state().here != .none and Keeping.movedLately(near.seen().*, now)) moved += 1;
    }
    // One program has just begun with memory that another left: it wants the next too.
    const sweeps = moved >= 4 or runs(place, .home);
    if (!Keeping.goTogether(place.group().*, now) and !sweeps) return .{};
    var left = Keeping.besides(place.group().*, moved, runs(place, .home), kernel.straddle.ahead(place.link));
    var also: u64 = 0;
    around = .{ .place = place };
    while (left != 0) : (left -= 1) {
        const near = while (around.next()) |near| {
            const page = near.state().*;
            if (page.here == .none and page.asked == .none and Keeping.goesBeside(near.seen().*, now)) break near;
        } else break;
        const step = protocol.need(.home, near.state().*, wanted) orelse continue;
        @atomicStore(u16, @as(*u16, @ptrCast(near.state())), @bitCast(step.page), .release);
        also |= bitOf(near.slot());
    }
    return .{ .which = also, .sweeps = sweeps };
}

/// Home asks for all of the 64 that went across beside another and stay there unasked for.
fn takeWrong(place: Place, wanted: protocol.Right) u64 {
    var also: u64 = 0;
    var around: Around = .{ .place = place };
    while (around.next()) |near| {
        const page = near.state().*;
        if (page.here != .none or page.asked != .none or !near.seen().marks.beside) continue;
        const step = protocol.need(.home, page, wanted) orelse continue;
        @atomicStore(u16, @as(*u16, @ptrCast(near.state())), @bitCast(step.page), .release);
        also |= bitOf(near.slot());
    }
    return also;
}

/// Whether the 64 pages before those around `place` have just gone the way it goes,
/// to `side`: whoever goes through memory needs what follows. Only a guess, looked at
/// without their bucket.
fn runs(place: Place, side: protocol.Side) bool {
    const first = place.offset & ~@as(u64, 63);
    if (first < 64 or first < place.region.firstPage() + 64) return false;
    const now = kernel.straddle.now();
    var gone: u32 = 0;
    for (first - 64..first) |offset| {
        const page: protocol.Page = @bitCast(@atomicLoad(u16, &kernel.straddle.states(place.link)[offset], .monotonic));
        if (Keeping.movedLately(kernel.straddle.seen(place.link)[offset], now)) gone += @intFromBool(switch (side) {
            .home => page.here != .none,
            .away => page.there == .write,
        });
    }
    return gone >= 48;
}

/// Which pages home gives with one the other host asks for, a bit for each: all
/// that no one has written yet to one who begins to write, which costs nothing, and
/// of the others the more, the more have gone already. One who begins to write what
/// it has read (`has`) is given the right to write the rest of what it has: no bytes.
/// One who wants back what came here beside another has all of that back.
fn giveBeside(place: Place, right: protocol.Right, has: bool) u64 {
    const now = kernel.straddle.now();
    const wrong = place.state().here != .none and place.seen().marks.beside;
    if (kernel.straddle.isFlushing(place.link) or !(wrong or Keeping.goTogether(place.group().*, now))) return 0;
    const chain = @atomicLoad(*Chain, &place.region.chain, .acquire);
    var moved: u32 = 1;
    var around: Around = .{ .place = place };
    while (around.next()) |near| if (near.state().there.covers(right) and Keeping.movedLately(near.seen().*, now)) {
        moved += 1;
    };
    var left = Keeping.besides(place.group().*, moved, right == .write and runs(place, .away), kernel.straddle.ahead(place.link));
    var given: u64 = 0;
    around = .{ .place = place };
    while (around.next()) |near| {
        const page = near.state().*;
        if (page.asked != .none or page.there.covers(right) or (has and page.there == .none)) continue;
        if (wrong) {
            if (page.here != .none and near.seen().marks.beside and near.isFree(right)) {
                given |= bitOf(near.slot());
                kernel.straddle.gaveBeside(place.link);
            }
            continue;
        }
        const untouched = switch (chain.inMemory(near.index)) {
            .absent => right == .write and page.there == .none,
            .page => false,
            // To be read from a file: not for one who has not asked.
            .elsewhere => continue,
        };
        if (!untouched and left == 0) continue;
        if (near.keepsFromAll() != 0 or !Keeping.goesBeside(near.seen().*, now) or !near.isFree(right)) continue;
        if (!untouched) left -= 1;
        given |= bitOf(near.slot());
        kernel.straddle.gaveBeside(place.link);
    }
    return given;
}

/// Unmaps the pages of `which`, a run at a time since each time costs every
/// processor its translations; and leaves of them those no device is at work in.
fn unmapAll(place: Place, which: u64, what: protocol.Unmap) u64 {
    if (what == .nothing) return which;
    var at: u32 = 0;
    while (at < 64) {
        const begins = at;
        var walked = false;
        while (at < 64 and which & bitOf(at) != 0) : (at += 1) {
            if (place.another(@intCast(at))) |near| walked = walked or near.state().walked;
        }
        if (at == begins) {
            at += 1;
            continue;
        }
        const first = place.another(@intCast(begins)) orelse continue;
        switch (what) {
            .everything => place.region.zapRun(first.index, at - begins, walked),
            else => place.region.protectRun(first.index, at - begins),
        }
    }
    if (sideOf(place.link) == .away) return which;
    var free = which;
    at = 0;
    while (at < 64) : (at += 1) if (which & bitOf(at) != 0) {
        if (place.another(@intCast(at))) |near| if (near.isPinned()) {
            free &= ~bitOf(at);
        };
    };
    return free;
}

/// When a page a device is at work in is looked at again.
const device_us = 20;

fn failed(failure: Layer.Error) c_int {
    return switch (failure) {
        error.OutOfMemory => -E.NOMEM,
        error.Unreadable => -E.IO,
    };
}

/// A message about a page came from the other host, or comes again after it was
/// left for later. `came` is its page's bytes, which the caller keeps; `also` says
/// which others of the 64 around it a `take` is about.
export fn virtax_straddle_arrived(memory: *Memory, link: *Link, offset: u64, kind: u32, right: u32, content: u32, also: u64, came: ?*kernel.Page) callconv(.c) c_int {
    const sweeps = kind == sweep;
    const message = read(if (sweeps) @backingInt(protocol.Kind.take) else kind, right, content) orelse return -E.INVAL;
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    if (!isExpected(sideOf(link), message.kind) or (also != 0 and message.kind != .take)) return -E.INVAL;
    const done = switch (message.kind) {
        .ask => wasAsked(place, message),
        .take => areTaken(place, message, also | bitOf(place.slot()), sweeps),
        .spare => areTaken(place, message, bitOf(place.slot()), false),
        else => place.do(protocol.arrived(place.state().*, message, settlingOf(link)), came, .{}),
    };
    // Away uses it: it did not go for nothing.
    if (message.kind == .left and message.right == .write) place.seen().marks.beside = false;
    done catch |failure| return failed(failure);
    return 0;
}

/// Away asks for a page that another has more of than it may keep: home has it back from there
/// first, and the ask arrives again then.
fn waitForOthers(place: Place, right: protocol.Right) Layer.Error!void {
    var all = place.others();
    while (all.next()) |other| {
        const step = protocol.need(.home, other.state().*, right) orelse continue;
        // Home goes on without one that is lost once it has gathered what it knows.
        const beside: Beside = if (step.send != null) takeBeside(other, right) else .{};
        try other.do(step, null, .{ .also = beside.which, .sweeps = beside.sweeps });
        kernel.straddle.pumpSoon(other.link, other.offset);
    }
    place.state().waits = true;
    kernel.straddle.park(place.link, place.offset, @backingInt(right));
}

/// Away asks home for a page.
fn wasAsked(place: Place, message: protocol.Message) Layer.Error!void {
    const held = place.keepsFromAll();
    if (held != 0) return kernel.straddle.later(place.link, place.offset, @backingInt(message.kind), @backingInt(message.right), held);
    if (!place.isFree(message.right)) return waitForOthers(place, message.right);
    if (place.state().here != .none) place.judge(kernel.straddle.now());
    const step = protocol.arrived(place.state().*, message, settlingOf(place.link));
    const own = bitOf(place.slot());
    var goes = own;
    // Those beside it are unmapped as it is: none goes with one that away was given
    // already, for which nothing is.
    if (step.unmap != .nothing) if (step.send) |answer| {
        goes |= giveBeside(place, message.right, answer.content != .bytes);
    };
    goes = unmapAll(place, goes, step.unmap);
    if (goes & own == 0) return kernel.straddle.later(place.link, place.offset, @backingInt(message.kind), @backingInt(message.right), device_us);
    try place.do(step, null, .{ .unmapped = true });
    if (step.park) kernel.straddle.park(place.link, place.offset, @backingInt(message.right));
    var around: Around = .{ .place = place };
    while (around.next()) |near| if (goes & bitOf(near.slot()) != 0) {
        try near.do(protocol.give(near.state().*, message.right, .beside), null, .{ .unmapped = true });
    };
}

/// A `take` whose others away gives too when it uses them: as it is sent.
const sweep = 9;

/// Home takes a page from away, `message` says, and others of `which` beside it: those
/// that are not used here, or all when it `sweeps`.
fn areTaken(place: Place, asked: protocol.Message, which: u64, sweeps: bool) Layer.Error!void {
    var everything: u64 = 0;
    var writes: u64 = 0;
    var neither: u64 = 0;
    const settling = settlingOf(place.link);
    lookAt(place, asked, which, sweeps, settling);
    var at: u32 = 0;
    while (at < 64) : (at += 1) if (which & bitOf(at) != 0) {
        const near = place.another(@intCast(at)) orelse continue;
        const message = near.isAsked(place, asked, sweeps);
        const held = near.keeps();
        if (held != 0) {
            kernel.straddle.later(place.link, near.offset, @backingInt(message.kind), @backingInt(message.right), held);
        } else switch (near.answers(message, settling).unmap) {
            .everything => everything |= bitOf(at),
            .writes => writes |= bitOf(at),
            .nothing => neither |= bitOf(at),
        }
    };
    _ = unmapAll(place, everything, .everything);
    _ = unmapAll(place, writes, .writes);
    at = 0;
    while (at < 64) : (at += 1) if ((everything | writes | neither) & bitOf(at) != 0) {
        const near = place.another(@intCast(at)) orelse continue;
        try near.do(near.answers(near.isAsked(place, asked, sweeps), settling), null, .{ .unmapped = true });
    };
}

/// Away looks which of the pages home asks for did not change since home had them last:
/// those go at once, and need no settlement. First no program here can write them.
fn lookAt(place: Place, asked: protocol.Message, which: u64, sweeps: bool, settling: protocol.Settling) void {
    var looked: u64 = 0;
    var at: u32 = 0;
    while (at < 64) : (at += 1) if (which & bitOf(at) != 0) {
        const near = place.another(@intCast(at)) orelse continue;
        if (near.isAsked(place, asked, sweeps).kind != .take or near.keeps() != 0) continue;
        if (protocol.look(near.state().*, settling)) |step| if (step.unmap == .writes) {
            looked |= bitOf(at);
        };
    };
    _ = unmapAll(place, looked, .writes);
    at = 0;
    while (at < 64) : (at += 1) if (looked & bitOf(at) != 0) {
        const near = place.another(@intCast(at)) orelse continue;
        const page = (near.held() catch continue) orelse continue;
        defer kernel.page.put(page);
        if (kernel.straddle.isTold(near.link, near.offset, page)) near.state().* = protocol.asTold(near.state().*);
    };
}

/// Which messages come to which host.
fn isExpected(side: protocol.Side, kind: protocol.Kind) bool {
    return switch (kind) {
        .ask, .left, .back, .settled => side == .home,
        .give, .beside, .take, .spare => side == .away,
    };
}

/// The message the other host sent, or null when it is none of ours.
fn read(kind: u32, right: u32, content: u32) ?protocol.Message {
    return .{
        .kind = switch (kind) {
            1 => .ask,
            2 => .give,
            3 => .take,
            4 => .left,
            5 => .back,
            6 => .beside,
            7 => .settled,
            8 => .spare,
            else => return null,
        },
        .right = switch (right) {
            0 => .none,
            1 => .read,
            2 => .write,
            else => return null,
        },
        .content = switch (content) {
            0 => .nothing,
            1 => .bytes,
            2 => .marks,
            else => return null,
        },
    };
}

export fn virtax_memory_pages(memory: *Memory) callconv(.c) u64 {
    return memory.pages;
}

/// Returns once whatever held a page of the memory still when it was called has
/// let it go.
export fn virtax_memory_settle(memory: *Memory) callconv(.c) void {
    memory.waitForFaults();
}

/// The memory lies on the host that `link` leads to too from now on, as that accounts for it:
/// every page is home's at first. Refused while it lies on another already, but at home.
export fn virtax_straddle_begin(memory: *Memory, link: *Link) callconv(.c) c_int {
    kernel.lock.hold();
    defer kernel.lock.release();
    const before = @atomicLoad(?*Link, &memory.straddle, .acquire);
    if (before) |other| if (sideOf(other) == .away or sideOf(link) == .away) return -E.BUSY;
    const first: protocol.Page = if (sideOf(link) == .home) .at_home else .away_at_first;
    @memset(kernel.straddle.states(link)[0..memory.pages], @bitCast(first));
    kernel.straddle.setNext(link, before);
    @atomicStore(?*Link, &memory.straddle, link, .release);
    memory.waitForFaults();
    // What this host mapped of a memory that is another's must be asked for. At
    // home, only what walkers go by from now on is known to be theirs too
    // (protocol.Page.walked), so what they went by before is mapped again.
    if (sideOf(link) == .away) memory.zap(0, memory.pages) else memory.zapWalked();
    return 0;
}

/// The memory lies on the host that `link` leads to no more. Returns once no fault looks at
/// `link`.
export fn virtax_straddle_end(memory: *Memory, link: *Link) callconv(.c) void {
    kernel.lock.hold();
    defer kernel.lock.release();
    var at = @atomicLoad(?*Link, &memory.straddle, .acquire);
    if (at == link) {
        @atomicStore(?*Link, &memory.straddle, kernel.straddle.next(link), .release);
    } else while (at) |before| : (at = kernel.straddle.next(before)) if (kernel.straddle.next(before) == link) {
        kernel.straddle.setNext(before, kernel.straddle.next(link));
        break;
    };
    memory.waitForFaults();
    // What the others asked for and waited for it to give up is home's to give now.
    at = @atomicLoad(?*Link, &memory.straddle, .acquire);
    while (at) |other| : (at = kernel.straddle.next(other)) kernel.straddle.unparkAll(other);
}

/// Away gives back every page it has, the machine no longer running on it: those
/// it wrote with their bytes. Returns how many it could not give yet, since it
/// still waits for an answer about them.
export fn virtax_straddle_give_back(memory: *Memory, link: *Link) callconv(.c) u64 {
    var kept: u64 = 0;
    var region = @atomicLoad(?*Region, &memory.regions, .acquire);
    while (region) |mapped| : (region = @atomicLoad(?*Region, &mapped.sibling, .acquire)) {
        var from: u64 = 0;
        while (from < mapped.pages) : (from += 64) {
            kept += giveBackGroup(link, mapped, from, @min(from + 64, mapped.pages));
            kernel.straddle.pump(link, mapped.firstPage() + from);
            kernel.straddle.drain(link);
            kernel.page.resched();
        }
    }
    return kept;
}

fn giveBackGroup(link: *Link, region: *Region, from: u64, to: u64) u64 {
    const bucket = Region.bucketOf(from);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    var kept: u64 = 0;
    for (from..to) |index| {
        const place: Place = .{ .link = link, .region = region, .offset = region.firstPage() + index, .index = index };
        const page = place.state().*;
        const step = protocol.giveBack(page, settlingOf(link) != .never) orelse {
            if (page.asked != .none) kept += 1;
            continue;
        };
        place.do(step, null, .{}) catch {
            kept += 1;
        };
    }
    return kept;
}

/// Home closes its account, the other host having given everything back: what it
/// only read, it has dropped unsaid. Returns how many pages are not here: none,
/// unless the other host went with them.
export fn virtax_straddle_close(memory: *Memory, link: *Link) callconv(.c) u64 {
    var missing: u64 = 0;
    var region = @atomicLoad(?*Region, &memory.regions, .acquire);
    while (region) |mapped| : (region = @atomicLoad(?*Region, &mapped.sibling, .acquire)) {
        var from: u64 = 0;
        while (from < mapped.pages) : (from += 64) {
            const bucket = Region.bucketOf(from);
            kernel.lock.holdBucket(mapped.table, bucket);
            defer kernel.lock.releaseBucket(mapped.table, bucket);
            for (from..@min(from + 64, mapped.pages)) |index| {
                const place: Place = .{ .link = link, .region = mapped, .offset = mapped.firstPage() + index, .index = index };
                const page = place.state();
                // Where the memory settles, home has every page's bytes as of the
                // last settlement: that is the machine's memory, whole.
                if (page.here == .none and settlingOf(link) == .never) missing += 1 else page.* = .at_home;
            }
        }
    }
    return missing;
}

/// A page that changed in this many settlements in a row stays open from then on,
/// until it has not changed in so many.
const opens_after = 3;
const closes_after = 8;

/// What becomes of a page that changed, as it settles.
fn becomes(link: *Link, page: protocol.Page, offset: u64) protocol.Settles {
    if (page.owed) return .closed;
    const times = kernel.straddle.times(link, offset);
    if (page.open) return if (times < closes_after) .open else .closed;
    return if (times >= opens_after) .open else .closed;
}

/// Away begins to settle, none of the machine's processors running here: every page
/// of the group at `first` that changed since it last did is of this settlement as it
/// is now. Those that stay open are copied and sent, the others only protected.
export fn virtax_straddle_cut_group(memory: *Memory, link: *Link, first: u64) callconv(.c) c_int {
    var from: u64 = 0;
    const region = memory.locate(first, &from) orelse return -E.INVAL;
    const bucket = Region.bucketOf(from);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    const to = @min(from + 64, region.pages);
    // Protected a run at a time: each time costs a look for who maps the pages. Those
    // that go as soon as this is over are unmapped now: that is not done twice.
    var closes: u64 = 0;
    var goes: u64 = 0;
    var walked = false;
    for (from..to) |index| {
        const page = stateAt(link, region, index);
        if (!page.changed) continue;
        if (!page.open) kernel.straddle.changedAgain(link, region.firstPage() + index);
        if (becomes(link, page, region.firstPage() + index) == .closed) closes |= bitOf(index - from);
        if (page.owed and page.keeps == .none) {
            goes |= bitOf(index - from);
            walked = walked or page.walked;
        }
    }
    for ([_]struct { u64, bool }{ .{ goes, true }, .{ closes & ~goes, false } }) |which| {
        var at = from;
        while (at < to) {
            const begins = at;
            while (at < to and which[0] & bitOf(at - from) != 0) at += 1;
            if (at == begins) at += 1 else if (which[1]) region.zapRun(begins, at - begins, walked) else region.protectRun(begins, at - begins);
        }
    }
    for (from..to) |index| {
        const place: Place = .{ .link = link, .region = region, .offset = region.firstPage() + index, .index = index };
        const how: protocol.Settles = if (closes & bitOf(index - from) != 0) .closed else .open;
        const page = place.state().*;
        if (how == .closed and !page.open) {
            const step = protocol.cut(page) orelse continue;
            @atomicStore(u16, @as(*u16, @ptrCast(place.state())), @bitCast(step.page), .release);
        } else {
            const step = protocol.settle(page, how) orelse continue;
            place.settle(step) catch |failure| return failed(failure);
        }
    }
    return 0;
}

/// As `virtax_straddle_cut_group`, of a memory whose written pages are logged: those
/// of the group that were written for the first time stay open from now on, and are
/// copied with the log. One that home has asked for is cut.
export fn virtax_straddle_open_group(memory: *Memory, link: *Link, first: u64) callconv(.c) c_int {
    var from: u64 = 0;
    const region = memory.locate(first, &from) orelse return -E.INVAL;
    const bucket = Region.bucketOf(from);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    for (from..@min(from + 64, region.pages)) |index| {
        const place: Place = .{ .link = link, .region = region, .offset = region.firstPage() + index, .index = index };
        const page = place.state().*;
        if (page.open) continue;
        const step = (if (page.owed) protocol.cut(page) else protocol.settle(page, .open)) orelse continue;
        if (page.owed) region.protectRun(index, 1);
        @atomicStore(u16, @as(*u16, @ptrCast(place.state())), @bitCast(step.page), .release);
    }
    return 0;
}

/// A page home has asked for is open: it is protected, copied and sent now, and goes
/// once the settlement is whole.
export fn virtax_straddle_close_owed(memory: *Memory, link: *Link, offset: u64) callconv(.c) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    const page = place.state().*;
    if (!page.owed or !page.open) return 0;
    const step = protocol.settle(page, .closed) orelse return 0;
    if (page.keeps == .none) region.zapOne(index, page.walked) else region.protectRun(index, 1);
    place.copyNow(step, null) catch |failure| return failed(failure);
    return 0;
}

/// Tells home of those pages of the group at `first` that the machine's processors wrote,
/// a bit of `which` for each, none of them running. One that is this host's no more, or is
/// protected already, went with its bytes.
export fn virtax_straddle_tell_logged(memory: *Memory, link: *Link, first: u64, which: u64, teller: *Teller) callconv(.c) c_int {
    var from: u64 = 0;
    const region = memory.locate(first, &from) orelse return -E.INVAL;
    const bucket = Region.bucketOf(from);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    var left = which;
    while (left != 0) : (left &= left - 1) {
        const index = from + @ctz(left);
        if (index >= region.pages) return -E.INVAL;
        const next = left & left - 1;
        if (next != 0) kernel.straddle.soon(link, first + @ctz(next));
        const place: Place = .{ .link = link, .region = region, .offset = first + @ctz(left), .index = index };
        const page = place.state().*;
        if (page.here != .write or !page.open) continue;
        const step = protocol.settle(page, .open) orelse continue;
        // Home has asked for it since the others that it waits for were closed.
        if (!step.page.open) region.protectRun(index, 1);
        place.copyNow(step, teller) catch |failure| return failed(failure);
    }
    return 0;
}

/// Copies and sends what is not yet of the group's pages that are of the settlement
/// under way, the machine's processors running again.
export fn virtax_straddle_copy_group(memory: *Memory, link: *Link, first: u64, teller: *Teller) callconv(.c) c_int {
    var from: u64 = 0;
    const region = memory.locate(first, &from) orelse return -E.INVAL;
    const bucket = Region.bucketOf(from);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    for (from..@min(from + 64, region.pages)) |index| {
        const place: Place = .{ .link = link, .region = region, .offset = region.firstPage() + index, .index = index };
        const step = protocol.copy(place.state().*) orelse continue;
        place.copyNow(step, teller) catch |failure| return failed(failure);
    }
    return 0;
}

fn bitOf(at: u64) u64 {
    return @as(u64, 1) << @intCast(at);
}

fn stateAt(link: *Link, region: *const Region, index: u64) protocol.Page {
    return @bitCast(kernel.straddle.states(link)[region.firstPage() + index]);
}

/// Away has said that all is settled: a page home asked for goes now.
export fn virtax_straddle_answer_owed(memory: *Memory, link: *Link, offset: u64) callconv(.c) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    const step = protocol.answerOwed(place.state().*) orelse return 0;
    place.do(step, null, .{}) catch return -E.NOMEM;
    return 0;
}

/// Whether only away may use the page now, and so what it settles of it is home's to take.
export fn virtax_straddle_is_aways(memory: *Memory, link: *Link, offset: u64) callconv(.c) bool {
    var index: u64 = 0;
    if (memory.locate(offset, &index) == null) return false;
    const page: protocol.Page = @bitCast(@atomicLoad(u16, &kernel.straddle.states(link)[offset], .acquire));
    return page.here == .none;
}

/// Home's own copy of a page that is away's to write, held for the caller: as it was when
/// it last settled there. Of zeros nothing is kept there either.
export fn virtax_straddle_settled_before(memory: *Memory, link: *Link, offset: u64, before: **kernel.Page) callconv(.c) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    if (place.state().here != .none) return -E.INVAL;
    const page = place.held() catch |failure| return failed(failure);
    before.* = page orelse return -E.INVAL;
    return 0;
}

/// Home has a whole settlement: this page's bytes, of which it kept `came` apart
/// (null for zeros), are its own copy's now. Who may use the page stays as it is.
export fn virtax_straddle_take_settled(memory: *Memory, link: *Link, offset: u64, came: ?*kernel.Page) callconv(.c) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    // Only a page that is away's to write can have changed there.
    if (place.state().here != .none) return -E.INVAL;
    place.install(@atomicLoad(*Chain, &region.chain, .acquire).top(), came) catch return -E.NOMEM;
    return 0;
}

/// The same of a page told by what changed in it since it last settled: made in home's
/// own copy, where nobody else has that, since nothing maps it while the page is away's.
export fn virtax_straddle_take_changes(memory: *Memory, link: *Link, offset: u64, told: *const anyopaque) callconv(.c) c_int {
    return takeInPlace(memory, link, offset, .{ .changes = told });
}

/// The same of a page told whole.
export fn virtax_straddle_take_bytes(memory: *Memory, link: *Link, offset: u64, bytes: *const anyopaque) callconv(.c) c_int {
    return takeInPlace(memory, link, offset, .{ .bytes = bytes });
}

/// The same of a page that was zeros, told by what is not.
export fn virtax_straddle_take_words(memory: *Memory, link: *Link, offset: u64, told: *const anyopaque) callconv(.c) c_int {
    return takeInPlace(memory, link, offset, .{ .words = told });
}

const Told = union(enum) { changes: *const anyopaque, words: *const anyopaque, bytes: *const anyopaque };

fn takeInPlace(memory: *Memory, link: *Link, offset: u64, told: Told) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.INVAL;
    const place: Place = .{ .link = link, .region = region, .offset = offset, .index = index };
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    // Only a page that is away's to write can have changed there.
    if (place.state().here != .none) return -E.INVAL;
    const own = @atomicLoad(*Chain, &region.chain, .acquire).top();
    if (kernel.store.get(own.store, index)) |page| if (page != kernel.page.zero() and kernel.page.isOnlyHeld(page)) {
        switch (told) {
            .changes, .words => |changes| kernel.straddle.change(page, changes),
            .bytes => |bytes| kernel.page.fill(page, bytes),
        }
        region.markReleased(index);
        return 0;
    };
    const page = switch (told) {
        .bytes => |bytes| kernel.page.of(bytes) orelse return -E.NOMEM,
        .words => |words| made: {
            const page = kernel.page.new() orelse return -E.NOMEM;
            kernel.straddle.change(page, words);
            break :made page;
        },
        .changes => |changes| changed: {
            const before = (place.held() catch |failure| return failed(failure)) orelse return -E.INVAL;
            defer kernel.page.put(before);
            const page = kernel.page.new() orelse return -E.NOMEM;
            kernel.page.copy(page, before);
            kernel.straddle.change(page, changes);
            break :changed page;
        },
    };
    defer kernel.page.put(page);
    place.install(own, page) catch return -E.NOMEM;
    return 0;
}

/// Whether the memory lies on other hosts too now: then nothing but its faults may
/// read or change its pages.
pub fn isOn(memory: ?*Memory) bool {
    const found = memory orelse return false;
    return @atomicLoad(?*Link, &found.straddle, .acquire) != null;
}

/// Whether a page may be given back to the host: only one that is all here.
pub fn mayRelease(memory: *Memory, offset: u64) bool {
    var at = @atomicLoad(?*Link, &memory.straddle, .acquire);
    while (at) |link| : (at = kernel.straddle.next(link)) {
        const page: protocol.Page = @bitCast(kernel.straddle.states(link)[offset]);
        if (page.here != .write or page.asked != .none) return false;
    }
    return true;
}
