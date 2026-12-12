//! A line diff (Myers' O((N+M)D) algorithm), as hunks with context.

use crate::record::Hunk;

/// One edit: `' '` same, `'-'` only in the old text, `'+'` only in the new.
fn edits<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, usize, usize)> {
    // Trim what both ends share: most changes touch a few lines of a long file.
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (ma, mb) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut out: Vec<(char, usize, usize)> = (0..pre).map(|i| (' ', i, i)).collect();
    let (n, m) = (ma.len() as isize, mb.len() as isize);
    let max = (n + m) as usize;
    let off = max as isize;
    let mut v = vec![0isize; 2 * max + 2];
    let mut trace: Vec<Vec<isize>> = vec![];
    'outer: for d in 0..=max as isize {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let i = (k + off) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && ma[x as usize] == mb[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                break 'outer;
            }
            k += 2;
        }
    }
    // Walk back through the trace.
    let mut mid = vec![];
    let (mut x, mut y) = (n, m);
    for d in (0..trace.len() as isize).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && v[(k - 1 + off) as usize] < v[(k + 1 + off) as usize]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = if d == 0 { 0 } else { v[(prev_k + off) as usize] };
        let prev_y = prev_x - prev_k;
        while x > prev_x.max(0) && y > prev_y.max(0) {
            x -= 1;
            y -= 1;
            mid.push((' ', x as usize, y as usize));
        }
        if d > 0 {
            if x == prev_x {
                y -= 1;
                mid.push(('+', x as usize, y as usize));
            } else {
                x -= 1;
                mid.push(('-', x as usize, y as usize));
            }
        }
    }
    mid.reverse();
    out.extend(mid.into_iter().map(|(c, x, y)| (c, x + pre, y + pre)));
    out.extend((0..suf).map(|i| (' ', a.len() - suf + i, b.len() - suf + i)));
    out
}

/// The hunks that turn `old` into `new`, with `ctx` lines of context around each change.
pub fn hunks(old: &str, new: &str, ctx: usize) -> Vec<Hunk> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let es = edits(&a, &b);
    let changed: Vec<usize> = es.iter().enumerate().filter(|(_, e)| e.0 != ' ').map(|(i, _)| i).collect();
    let mut out = vec![];
    let mut i = 0;
    while i < changed.len() {
        let start = changed[i].saturating_sub(ctx);
        let mut end = changed[i];
        while i + 1 < changed.len() && changed[i + 1] <= end + 2 * ctx + 1 {
            i += 1;
            end = changed[i];
        }
        let end = (end + ctx).min(es.len() - 1);
        let (_, ox, oy) = es[start];
        let lines = es[start..=end]
            .iter()
            .map(|&(c, x, y)| (c, if c == '+' { b[y].to_string() } else { a[x].to_string() }))
            .collect();
        out.push(Hunk { old_start: ox + 1, new_start: oy + 1, lines });
        i += 1;
    }
    out
}

/// Lines added and removed.
pub fn counts(h: &[Hunk]) -> (usize, usize) {
    let add = h.iter().flat_map(|h| &h.lines).filter(|l| l.0 == '+').count();
    let rem = h.iter().flat_map(|h| &h.lines).filter(|l| l.0 == '-').count();
    (add, rem)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &str, hs: &[Hunk]) -> String {
        let a: Vec<&str> = old.lines().collect();
        let mut out: Vec<String> = vec![];
        let mut at = 0;
        for h in hs {
            while at + 1 < h.old_start {
                out.push(a[at].to_string());
                at += 1;
            }
            for (c, t) in &h.lines {
                match c {
                    ' ' => {
                        out.push(t.clone());
                        at += 1;
                    }
                    '-' => at += 1,
                    _ => out.push(t.clone()),
                }
            }
        }
        out.extend(a[at..].iter().map(|s| s.to_string()));
        out.join("\n")
    }

    #[test]
    fn round_trips() {
        let cases = [
            ("a\nb\nc", "a\nx\nc"),
            ("", "a\nb"),
            ("a\nb", ""),
            ("a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk", "a\nb\nC\nd\ne\nf\ng\nh\nI\nj\nk\nl"),
            ("x\ny\nz", "x\ny\nz"),
            ("1\n2\n3\n4", "0\n1\n3\n4\n5"),
        ];
        for (o, n) in cases {
            let hs = hunks(o, n, 3);
            assert_eq!(apply(o, &hs), n, "{o:?} -> {n:?}: {hs:?}");
        }
    }

    #[test]
    fn hunk_positions() {
        let old = (1..=20).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        let new = old.replace("\n10\n", "\nten\n");
        let hs = hunks(&old, &new, 2);
        assert_eq!(hs.len(), 1);
        assert_eq!((hs[0].old_start, hs[0].new_start), (8, 8));
        assert_eq!(counts(&hs), (1, 1));
        let far = old.replace("\n2\n", "\ntwo\n").replace("\n19\n", "\nnineteen\n");
        assert_eq!(hunks(&old, &far, 2).len(), 2);
    }
}
