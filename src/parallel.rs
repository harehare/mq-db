//! Ordered data parallelism on scoped threads.

/// `items.iter().map(f)` in order, spread over threads that each get at least
/// `min_per_thread` items; fewer items than that run on the calling thread.
pub(crate) fn map<T: Sync, R: Send>(
    items: &[T],
    min_per_thread: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len() / min_per_thread.max(1));

    if threads <= 1 {
        return items.iter().map(f).collect();
    }

    let f = &f;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|chunk| scope.spawn(move || chunk.iter().map(f).collect::<Vec<_>>()))
            .collect();

        workers
            .into_iter()
            .flat_map(|w| w.join().expect("parallel map worker panicked"))
            .collect()
    })
}

/// [`map`] that gives `f` each item, so what an item holds is freed once it is done.
pub(crate) fn map_owned<T: Send, R: Send>(
    items: Vec<T>,
    min_per_thread: usize,
    f: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len() / min_per_thread.max(1));

    if threads <= 1 {
        return items.into_iter().map(f).collect();
    }

    let size = items.len().div_ceil(threads);
    let mut items = items.into_iter();
    let chunks: Vec<Vec<T>> = std::iter::from_fn(|| {
        let chunk: Vec<T> = items.by_ref().take(size).collect();
        (!chunk.is_empty()).then_some(chunk)
    })
    .collect();
    let f = &f;

    std::thread::scope(|scope| {
        let workers: Vec<_> = chunks
            .into_iter()
            .map(|chunk| scope.spawn(move || chunk.into_iter().map(f).collect::<Vec<_>>()))
            .collect();

        workers
            .into_iter()
            .flat_map(|w| w.join().expect("parallel map worker panicked"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    #[rstest::rstest]
    #[case(0, 1)]
    #[case(1, 1)]
    #[case(7, 100)]
    #[case(1000, 1)]
    #[case(1001, 64)]
    fn keeps_every_item_in_order(#[case] len: usize, #[case] min_per_thread: usize) {
        let items: Vec<usize> = (0..len).collect();
        let doubled: Vec<usize> = items.iter().map(|i| i * 2).collect();

        assert_eq!(super::map(&items, min_per_thread, |i| i * 2), doubled);
        assert_eq!(super::map_owned(items, min_per_thread, |i| i * 2), doubled);
    }
}
