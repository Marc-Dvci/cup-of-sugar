const kernel = @import("kernel.zig");
const Away = @import("Away.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Memory = @import("Memory.zig");
const Region = @import("Region.zig");
const Straddle = @import("Straddle.zig");

const E = kernel.E;

/// A page copied up is unmapped everywhere before it is copied, not after:
/// every write to it from then on faults, waits for the bucket, and goes to
/// the own layer's copy.
const Copying = struct {
    region: *Region,
    index: u64,
    current: ?*kernel.Page,
    zapped: bool = false,

    /// The page below needs unmapping only where this region may map it:
    /// the fault's own mapping has it, or a read fault of the region mapped
    /// it, or a freeze left it there. Other regions that map it (machines
    /// started from the same point) have it in mappings of their own.
    pub fn before(copying: *Copying) void {
        if (copying.current == null and !copying.region.mayMapBelow(copying.index)) return;
        copying.region.zap(copying.index, 1);
        copying.zapped = true;
    }
};

fn served(region: *Region, index: u64, fault: *kernel.VmFault, write: bool, current: ?*kernel.Page) Layer.Error!u32 {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    if (!write) {
        if (try chain.top().lookup(index)) |page| return kernel.page.insert(fault, page, false);
        const page = (try chain.below(index, chain.depth - 1)) orelse kernel.page.zero();
        region.markMappedBelow(index);
        return kernel.page.insert(fault, page, false);
    }
    var copying = Copying{ .region = region, .index = index, .current = current };
    const own = try chain.owned(index, &copying);
    if (own.displaced != null) kernel.hooks.holdCopied();
    region.markWritten(index);
    // The page displaced is mapped in this region only where the region may
    // map it from below, or, for the zero page its own layer held, wherever
    // the zero page is: a page below that only other regions map is mapped
    // in none of this region's mappings. A page no layer has is mapped from
    // below only by a read fault, which marks it first, so the mark alone
    // says whether the zero page may be mapped in its place: the zero page
    // mapped for other pages, of this region or of any other, is not.
    const stale = !copying.zapped and if (current) |mapped|
        mapped != own.page
    else if (own.displaced) |displaced|
        region.mayMapBelow(index) or (own.held and kernel.page.isMapped(displaced))
    else
        false;
    if (own.displaced != null) region.clearMappedBelow(index);
    if (stale) region.zap(index, 1);
    return kernel.page.insert(fault, own.page, true);
}

/// How many pages of memory serving the fault takes, as `served` takes them:
/// one brought back from where it is put away, one read from a layer's
/// file, and for a write the one made in the own layer, unless the own layer
/// has the page already. A page held as zeros is made anew for a write; a
/// read of a page no layer has maps the zero page, which takes none.
fn needed(region: *Region, index: u64, write: bool) u64 {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    var level = chain.depth;
    var first = true;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        var entry: u64 = 0;
        if (kernel.store.look(layer.store, index, &entry)) |page| {
            if (!write) return 0;
            if (first) return if (page == kernel.page.zero()) 1 else 0;
            return 1;
        }
        if (Away.slotOf(entry) != 0) return if (write and !first) 2 else 1;
        if (layer.origin == .file and index < layer.pages and !kernel.store.isAbsent(layer.store, index)) return if (write) 2 else 1;
        first = false;
    }
    return if (write) 1 else 0;
}

fn resident(chain: *const Chain, index: u64) ?*kernel.Page {
    var level = chain.depth;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        var entry: u64 = 0;
        if (kernel.store.look(layer.store, index, &entry)) |page| return page;
        if (Away.slotOf(entry) != 0) return null;
        if (layer.origin == .file and !kernel.store.isAbsent(layer.store, index)) return null;
    }
    return null;
}

fn bringing(region: *Region, index: u64) bool {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    var level = chain.depth;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        var entry: u64 = 0;
        if (kernel.store.look(layer.store, index, &entry) != null) return false;
        if (Away.slotOf(entry) != 0) return true;
    }
    return false;
}

fn around(memory: *Memory, region: *Region, offset: u64, index: u64, fault: *kernel.VmFault) void {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    const first = index & ~@as(u64, Away.run_pages - 1);
    var at = first;
    while (at < first + Away.run_pages and at < region.pages) : (at += 1) {
        if (at == index) continue;
        const near = offset - index + at;
        var located: u64 = 0;
        if (memory.locate(near, &located) != region or located != at) continue;
        const page = resident(chain, at) orelse continue;
        if (kernel.store.get(chain.top().store, at) != page) region.markMappedBelow(at);
        _ = kernel.page.insertNear(fault, @as(i64, @intCast(at)) - @as(i64, @intCast(index)), page);
    }
}

/// How long at most a fault that is not to wait waits all the same for the other
/// host. It ends sooner when that is lost, or its processor is called away.
const a_moment_us = 100_000;

/// Ends a fault on a page the other host has to answer for first, and has been
/// asked for, letting its bucket go: it waits as it may, then is tried again.
fn across(link: *kernel.straddle.Straddle, region: *Region, bucket: u32, offset: u64, index: u64, fault: *kernel.VmFault, write: bool, mapped: bool) u32 {
    kernel.straddle.hold(link);
    defer kernel.straddle.put(link);
    // As for room: page_mkwrite can neither drop its lock nor be retried, so the
    // page is unmapped, and the access faults again through ->fault, which can.
    if (mapped) region.zap(index, 1);
    kernel.lock.releaseBucket(region.table, bucket);
    kernel.straddle.pump(link, offset);
    if (mapped) return kernel.fault.nopage();
    switch (kernel.fault.waiting(fault)) {
        // KVM asks so first, to have a worker of its own wait instead: the page is here
        // sooner than that worker would be. A processor called away, to be held still,
        // leaves the page to come, and finds it when it is back.
        .not_at_all => {
            const came = kernel.straddle.wait(link, offset, write, fault, a_moment_us);
            return if (came) kernel.fault.nopage() else kernel.fault.retry();
        },
        // Nothing of the VMA, the memory or the region is touched once the lock
        // is dropped: they may be gone. The link is held.
        .after_release => {
            kernel.fault.release(fault);
            _ = kernel.straddle.wait(link, offset, write, fault, 0);
            return kernel.fault.retry();
        },
        .in_place => {
            _ = kernel.straddle.wait(link, offset, write, fault, 0);
            return kernel.fault.nopage();
        },
    }
}

export fn virtax_fault(memory: *Memory, mapped_at: u64, fault: *kernel.VmFault, write: bool, current: ?*kernel.Page) callconv(.c) c_int {
    const walker = mapped_at >= Memory.walked_from;
    const offset = if (walker) mapped_at - Memory.walked_from else mapped_at;
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.FAULT;
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    if (Away.limited()) {
        const need = needed(region, index, write);
        if (need != 0) {
            kernel.lock.releaseBucket(region.table, bucket);
            if (!Away.roomNow(need)) {
                // page_mkwrite can neither drop its lock nor be retried: the
                // page is unmapped, so that the access faults again as not
                // present, through ->fault, which can.
                if (current != null) {
                    kernel.lock.holdBucket(region.table, bucket);
                    region.zap(index, 1);
                    kernel.lock.releaseBucket(region.table, bucket);
                    return @intCast(kernel.fault.nopage());
                }
                switch (kernel.fault.waiting(fault)) {
                    .not_at_all => return @intCast(kernel.fault.retry()),
                    // Nothing of the VMA, the memory or the region is touched
                    // once the lock is dropped: they may be gone.
                    .after_release => {
                        kernel.fault.release(fault);
                        _ = Away.room(need);
                        return @intCast(kernel.fault.retry());
                    },
                    .in_place => if (Away.room(need) != 0) return @intCast(kernel.fault.nopage()),
                }
            }
            kernel.lock.holdBucket(region.table, bucket);
        }
    }
    const straddle = @atomicLoad(?*kernel.straddle.Straddle, &memory.straddle, .acquire);
    // KVM's worker would ask for the page to write it, whatever the machine wants, and
    // take it from the other host's readers: the processor asks again itself.
    if (straddle) |link| if (kernel.fault.isWorkers() and !Straddle.isHere(link, offset, write and !walker)) {
        kernel.lock.releaseBucket(region.table, bucket);
        return -E.IO;
    };
    if (straddle) |link| switch (Straddle.allow(link, region, offset, index, write, walker)) {
        .now => {},
        .later => |asked| return @intCast(across(asked, region, bucket, offset, index, fault, write and !walker, current != null)),
        .never => {
            kernel.lock.releaseBucket(region.table, bucket);
            return -E.IO;
        },
    };
    defer kernel.lock.releaseBucket(region.table, bucket);
    const brought = bringing(region, index);
    const answer = served(region, index, fault, write, current) catch |failure| return switch (failure) {
        error.OutOfMemory => -E.NOMEM,
        error.Unreadable => -E.IO,
    };
    // Beside a page brought back, only pages known to be this host's are mapped.
    if (brought and straddle == null) around(memory, region, offset, index, fault);
    return @intCast(answer);
}
