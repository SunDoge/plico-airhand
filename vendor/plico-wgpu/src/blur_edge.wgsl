fn coordinate(x: i32, n: i32) -> i32 {
    if params.edge == 1u {
        return clamp(x, 0, n - 1);
    }
    if params.edge == 2u {
        return ((x % n) + n) % n;
    }
    let v = ((x % (2 * n)) + 2 * n) % (2 * n);
    return min(v, 2 * n - 1 - v);
}
