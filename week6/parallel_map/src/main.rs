use crossbeam_channel;
use std::{thread, time};

fn parallel_map<T, U, F>(input_vec: Vec<T>, num_threads: usize, f: F) -> Vec<U>
where
    F: FnOnce(T) -> U + Send + Copy + 'static,
    T: Send + 'static,
    U: Send + 'static + Default,
{
    let time_start = time::Instant::now();
    let (sender, receiver) = crossbeam_channel::unbounded();
    for item in input_vec.into_iter().enumerate() {
        sender.send(item).unwrap();
    }
    drop(sender); // close channel so workers can exit

    let mut threads = Vec::new();
    for _ in 0..num_threads {
        let receiver = receiver.clone();
        threads.push(thread::spawn(move || {
            let mut partial = Vec::new();
            while let Ok((i, x)) = receiver.recv() {
                partial.push((i, f(x)));
            }
            partial
        }));
    }

    let mut pairs: Vec<_> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    pairs.sort_by_key(|(i, _)| *i);
    let output = pairs.into_iter().map(|(_, v)| v).collect();

    println!("Time taken: {:?}", time_start.elapsed());
    output
}

fn main() {
    let v = vec![6, 7, 8, 9, 10, 1, 2, 3, 4, 5, 12, 18, 11, 5, 20];
    let squares = parallel_map(v, 10, |num| {
        println!("{} squared is {}", num, num * num);
        thread::sleep(time::Duration::from_millis(500));
        num * num
    });
    println!("squares: {:?}", squares);
}
