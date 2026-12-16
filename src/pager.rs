//! Concurrent page fetching: run `f` for a window of page numbers in parallel.
//!
//! Request *starts* are still spaced out by the shared throttle in `HttpClient`, so this never
//! hammers a site faster than `--delay` allows; it just hides per-request latency.

pub fn fetch_window<T: Send>(pages: &[u32], f: impl Fn(u32) -> T + Sync) -> Vec<T> {
    if pages.len() <= 1 {
        return pages.iter().map(|&p| f(p)).collect();
    }
    std::thread::scope(|s| {
        let handles: Vec<_> = pages
            .iter()
            .map(|&p| {
                let f = &f;
                s.spawn(move || f(p))
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("page worker panicked")).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::fetch_window;

    #[test]
    fn keeps_page_order() {
        let out = fetch_window(&[3, 1, 2], |p| {
            std::thread::sleep(std::time::Duration::from_millis((4 - p as u64) * 10));
            p * 10
        });
        assert_eq!(out, vec![30, 10, 20]);
    }
}
