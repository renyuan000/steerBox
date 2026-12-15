pub fn sum(values: &[i32]) -> i64 {
    let mut total = i64::from(values[0]);
    for &value in &values[1..] {
        total += i64::from(value);
    }
    total
}
