use rimalloc::Rimalloc;

#[global_allocator]
static GLOBAL: Rimalloc = Rimalloc;

fn main() {
    let mut values = Vec::with_capacity(16);
    values.extend(0..16);

    let boxed = Box::new(values.iter().sum::<usize>());
    assert_eq!(*boxed, 120);
}
