// work on the pixels of large pictures, shared among threads

// how many threads run at once, which some systems read files to find out
pub(crate) fn cores() -> usize {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |cores| cores.get()))
}

// how many share this many pixels, `worth_one` of which keep one busy for a good while longer
// than it takes to start
pub(crate) fn sharers(pixels: usize, worth_one: usize) -> usize {
    const MOST: usize = 6;
    match pixels / worth_one {
        0 | 1 => 1,
        parts => parts.min((cores() / 2).clamp(1, MOST)),
    }
}

// has the threads work on so many rows of a picture each, given the number of the first of them
pub(crate) fn share_rows<T: Send>(
    pixels: &mut [T],
    stride: usize,
    threads: usize,
    work: impl Fn(usize, &mut [T]) + Sync,
) {
    let rows = pixels.len() / stride.max(1);
    if threads < 2 || rows < 2 {
        return work(0, pixels);
    }
    let each = rows.div_ceil(threads);
    std::thread::scope(|scope| {
        let mut parts = pixels.chunks_mut(each * stride).enumerate();
        let own = parts.next();
        for (nth, part) in parts {
            let work = &work;
            scope.spawn(move || work(nth * each, part));
        }
        if let Some((_, part)) = own {
            work(0, part);
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn rows_are_shared_out_once_each() {
        for (rows, threads) in [(0, 3), (1, 3), (7, 3), (8, 4), (100, 6)] {
            let mut pixels = vec![0; rows * 5];
            super::share_rows(&mut pixels, 5, threads, |first, part| {
                for (row, pixels) in part.chunks_mut(5).enumerate() {
                    pixels[0] += (first + row) as u8;
                    pixels[1] += 1;
                }
            });
            for (row, pixels) in pixels.chunks(5).enumerate() {
                assert_eq!(pixels, [row as u8, 1, 0, 0, 0]);
            }
        }
    }
}
