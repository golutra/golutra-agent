# /// script
# dependencies = ["z3-solver==5.5.0.0"]
# ///
"""运行 uv run tools/prove_invariants.py 检查算术模型。Rust 实现另由属性测试对照。"""

from z3 import And, Bools, If, Ints, Not, Or, Solver, sat, unsat


def prove(name, domain, claim):
    solver = Solver()
    solver.add(domain)
    if solver.check() != sat:
        raise RuntimeError(f"{name} 的前提为空或不可判定")
    solver.add(Not(claim))
    result = solver.check()
    if result != unsat:
        raise AssertionError((name, solver.model() if result == sat else result))
    print(name, result)


def framing():
    # LF 计入实际读取量。前提是流中还有一个完整帧，limit + 1 可表示。
    n, limit, tail = Ints("content limit tail")
    read = If(n < limit, n, limit) + 1
    prove(
        "frame",
        And(n >= 0, limit >= 0, tail >= 0),
        And(
            read <= limit + 1,
            n + 1 + tail - read >= tail,
            (read == n + 1) == (n <= limit),
        ),
    )


def queue():
    # x、y 是 JSON 字符串内部编码长度。逐字节转义使连接长度可加。
    base, x, y, used, limit = Ints("base x y used limit")
    old = base + x + 2
    merged = old + (y + 2 - 2)
    admitted = used + merged - old <= limit
    prove(
        "stream",
        And(base >= 0, x >= 0, y >= 0, old <= used, used <= limit),
        And(
            merged == base + (x + y) + 2,
            admitted == (used - old + base + x + y + 2 <= limit),
            If(admitted, used - old + merged, used) <= limit,
        ),
    )


def viewport():
    start, end, rows, visible, request = Ints("start end rows visible request")
    maximum = If(visible == 0, 0, If(rows < visible, 0, rows - visible))
    current = If(request < maximum, request, maximum)
    top = If(
        visible == 0,
        0,
        If(
            end - start > visible,
            start,
            If(
                start < current,
                start,
                If(end > current + visible, end - visible, current),
            ),
        ),
    )
    prove(
        "picker",
        And(start >= 0, start < end, end <= rows, visible >= 0, request >= 0),
        And(
            top >= 0,
            top <= maximum,
            If(
                visible == 0,
                top == 0,
                And(
                    top <= start,
                    top + visible >= If(end > start + visible, start + visible, end),
                ),
            ),
        ),
    )
    height, offset = Ints("height offset")
    y = If(offset < 65535 - height, offset, 65535 - height)
    prove(
        "ratatui",
        And(height >= 0, height <= 65535, offset >= 0),
        And(y >= 0, y <= offset, y + height <= 65535),
    )


def columns():
    # 由总宽度的单调性，mid 可行当且仅当 mid 不超过最大可行上限。
    lo, hi, best = Ints("lo hi best")
    mid = lo + (hi - lo + 1) / 2
    left = If(mid <= best, mid, lo)
    right = If(mid <= best, hi, mid - 1)
    prove(
        "column_search",
        And(7 <= lo, lo < hi, lo <= best, best <= hi),
        And(lo < mid, mid <= hi, left <= best, best <= right, right - left < hi - lo),
    )
    # 每列从上限 c 到 c+1 的边际增量。对列求和即为可再增宽的列数。
    w, cap = Ints("width cap")
    at = If(w < cap, w, cap)
    after = If(w < cap + 1, w, cap + 1)
    prove("column_step", And(w >= 7, cap >= 7), after - at == If(w > cap, 1, 0))
    # 归纳步。已处理的可增宽列为 i，extra 是初始剩余格。
    i, extra = Ints("i extra")
    assigned = If(i < extra, i, extra)
    prove(
        "column_remainder",
        And(i >= 0, extra >= 0),
        assigned + If(extra > assigned, 1, 0) == If(i + 1 < extra, i + 1, extra),
    )


def delegation():
    # 检查逐项扣减时的下溢拒绝策略，允许已用额度超过配置上限的恢复记录。
    cap, spent, reserved, requested = Ints("cap spent reserved requested")
    valid = And(*[And(v >= 0, v < 2**64) for v in (cap, spent, reserved, requested)])
    remaining = cap - spent - reserved
    fits = And(cap >= spent, cap - spent >= reserved, remaining >= requested)
    prove("admission", valid, fits == (spent + reserved + requested <= cap))
    prove(
        "unknown_cost",
        And(valid, remaining > 0),
        And(remaining <= cap, spent + reserved + remaining == cap),
    )


def accounting():
    # 仅在缺少显式未缓存输入、总数和缓存读数均有效时执行推导。
    total, cached = Ints("total cached")
    cold = total - cached
    prove(
        "cache",
        And(total >= 0, cached >= 0, cached <= total),
        And(cold >= 0, cold <= total, cold + cached == total),
    )

    # 锁内计数的归纳步。持有者数包含 acquire 已加计数但尚未交付的租约。
    live, pending, active = Ints("live pending active")
    domain = And(live >= 0, pending >= 0, active == live + pending, active < 2**64 - 1)
    prove("acquire", domain, active + 1 == live + (pending + 1))
    prove(
        "revoke_pending",
        And(domain, pending > 0),
        And(active > 0, active - 1 == live + (pending - 1)),
    )
    prove(
        "drop_live",
        And(domain, live > 0),
        And(active > 0, active - 1 == (live - 1) + pending),
    )


def guards():
    # 只对实际执行分支的代数前提求解，不假设外层调用已完成鉴权。
    first, second = Bools("in_first in_second")
    prove("replay_key", Or(first, second), Not(And(Not(first), Not(second))))
    update, add, delete, previous = Bools("update add delete previous_delete")
    valid = And(
        Or(update, add, delete),
        Not(Or(And(update, add), And(add, delete), And(delete, update))),
    )
    prove("replacement", And(valid, add, previous), Not(Or(update, delete)))

    # 等待记录只保留同一作用域下的最大序号。两个片段的归并可归纳到任意非空序列。
    a, b, cutoff = Ints("a b cutoff")
    prove(
        "wait_sequence",
        And(a >= 0, b >= 0, cutoff >= 0),
        (If(a > b, a, b) > cutoff) == Or(a > cutoff, b > cutoff),
    )


def session_refresh():
    # 整数代表完整的 (session, task, debug) 绑定。旧刷新可在切换前已经启动。
    old, handoff, ready, inflight = Ints("old handoff ready inflight")
    accepted, running, pending = Bools("accepted running pending")
    current = If(accepted, ready, handoff)
    invalidate = old != current
    binding = If(invalidate, current, old)
    retained = And(running, Not(invalidate))
    next_job = If(retained, inflight, current)
    prove(
        "session_refresh",
        Or(Not(running), inflight == old),
        And(
            binding == current,
            Or(Not(Or(retained, pending, invalidate)), next_job == binding),
        ),
    )


def quote_state():
    # 0 表示没有引号，34 和 39 分别是双引号和单引号。只考虑未提前返回的步。
    state, char = Ints("quote char")
    (escaped,) = Bools("escaped")
    opening = And(state == 0, Or(char == 34, char == 39))
    closing = And(state != 0, char == state)
    after = If(escaped, state, If(opening, char, If(closing, 0, state)))
    prove(
        "quote_state",
        Or(state == 0, state == 34, state == 39),
        Or(after == 0, after == 34, after == 39),
    )


def retry_loop():
    # SQLite 打开、迁移和共享锁均使用闭区间，最后一次不得继续循环。
    index, last = Ints("index last")
    prove(
        "sqlite_retry",
        And(index >= 0, index <= last, index < last),
        And(index + 1 <= last, last - (index + 1) < last - index),
    )


def retry():
    # 模 21 后分桶与请求种子如何溢出无关。
    bucket, attempt = Ints("bucket attempt")
    base = If(attempt <= 1, 5000, 15000)
    delay = (base * (100 + bucket / 2)) / 100
    prove(
        "capacity",
        And(bucket >= 0, bucket < 21, attempt >= 0),
        And(delay >= base, 10 * delay <= 11 * base),
    )


def history_cache():
    # 按原始下标描述交换后删除前缀的效果，-1 表示没有有效摘要。
    n, cap, k, i, j = Ints("size capacity summary i j")
    cut = n - cap

    def source(index):
        return If(And(index == 0, k >= 0, k < cut), k, cut + index)

    domain = And(n > cap, cap > 0, k >= -1, k < n)
    prove(
        "history_suffix",
        And(domain, i >= 0, i < cap, j >= i, j < cap),
        And(source(i) >= 0, source(j) < n, Or(i == j, source(i) < source(j)),
            Or(i == 0, source(i) == cut + i)),
    )
    pos = If(k < cut, 0, k - cut)
    prove(
        "history_summary",
        And(domain, k >= 0),
        And(pos >= 0, pos < cap, source(pos) == k),
    )
    # 乱序增量和按序回放都选择最大有效序号。-1 为初值。
    a, b = Ints("prior incoming")
    next_seq = If(b > a, b, a)
    prove(
        "summary_order",
        And(a >= -1, b >= 0),
        And(next_seq >= a, next_seq >= b, next_seq == If(a > b, a, b)),
    )


def context_budget():
    # 按字符计量，固定开销含标题或换行与置信度。饱和上限只会收紧预算。
    budget, used, left, overhead, body = Ints("budget used left overhead body")
    cost = overhead + body
    prove(
        "memory_join",
        And(used >= 0, left >= 0, used + left <= 4 * budget, overhead >= 0,
            body > 0, body <= If(left > overhead, left - overhead, 0)),
        And(left >= cost, (used + cost + 3) / 4 <= budget),
    )
    # 进入非截断分支需要额外一个 token。截短后的长事实永远不能进入该分支。
    (size,) = Ints("normalized_length")
    prefix = If(size > 4 * budget, 4 * budget, size)
    accepts = used + (prefix + 3) / 4 + 1 <= budget
    prove(
        "fallback_prefix",
        And(budget >= 0, used >= 0, size > 0),
        And(accepts == (used + (size + 3) / 4 + 1 <= budget),
            Or(Not(accepts), prefix == size)),
    )


def prefix_step():
    # 每步开始时已经输出完整的已读前缀，space 仅标记尚未确认的词间空白。
    n, limit = Ints("written limit")
    space, whitespace = Bools("space whitespace")
    # 参考分词器的下一个非空白字符可能还要补一个分隔符。
    full = If(whitespace, n, n + If(space, 2, 1))
    after_space = If(space, n + 1, n)
    written = If(whitespace, n, If(after_space == limit, after_space, after_space + 1))
    prove(
        "prefix_length",
        And(n >= 0, n < limit, Or(Not(space), n > 0)),
        And(written <= limit, written == If(full < limit, full, limit)),
    )


def parallel_reports():
    # 准备阶段按源顺序得到 n 个请求。调度可乱序完成，但 buffered 按输入次序给出结果。
    count, popped, offset = Ints("count popped offset")
    # 已出队 popped 个结果时，余队中第 offset 项来自 popped + offset。
    prove(
        "parallel_pop",
        And(count > 0, popped >= 0, popped < count, offset >= 0,
            offset < count - popped - 1),
        And(popped + (offset + 1) == (popped + 1) + offset,
            (popped + 1) + offset < count),
    )


def queued_turn_state():
    # 0 表示无载荷，正整数代表任意 JSON 值。无关事件不改变已有状态。
    # 归纳假设为上一前缀的逐条归约等于最后相关行解码，空历史均为 0。
    folded, previous, value, kind = Ints("folded previous value kind")
    (same_turn,) = Bools("same_turn")
    writes = Or(kind == 1, kind == 2)
    clears = Or(kind == 3, kind == 4)
    step = If(same_turn, If(writes, value, If(clears, 0, folded)), folded)
    selected = If(And(same_turn, kind >= 1, kind <= 4), If(kind <= 2, value, 0), previous)
    prove(
        "queued_turn_induction",
        And(folded == previous, previous >= 0, value >= 0),
        step == selected,
    )


def rollout_gap():
    # 已提交行的序号唯一且按整数递增。序号相邻时跳过区间查询不会漏行。
    last, current, candidate = Ints("last current candidate")
    (same_session,) = Bools("same_session")
    missing = And(same_session, candidate > last, candidate < current)
    probe = And(current != last + 1, missing)
    prove("rollout_gap", And(last >= 0, current > last), probe == missing)


def evaluation_claim():
    # 假设同一作业的重新领取严格增加代次，旧执行者即使复用 worker 名也不能提交。
    attempt, stored, now, deadline = Ints("attempt stored now deadline")
    owner, running = Bools("owner running")
    commit = And(owner, running, attempt == stored, deadline > now)
    prove(
        "evaluation_claim",
        And(attempt > 0, stored >= attempt, Or(stored > attempt, now >= deadline)),
        Not(commit),
    )


if __name__ == "__main__":
    queued_turn_state()
    rollout_gap()
    evaluation_claim()
    prefix_step()
    parallel_reports()
    history_cache()
    context_budget()
    framing()
    queue()
    viewport()
    columns()
    retry()
    delegation()
    retry_loop()
    accounting()
    guards()
    session_refresh()
    quote_state()
