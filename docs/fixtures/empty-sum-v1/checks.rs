#[path = "src/lib.rs"]
mod subject;

use subject::sum;

#[test]
fn empty() {
    assert_eq!(sum(&[]), 0);
}

#[test]
fn singleton() {
    assert_eq!(sum(&[7]), 7);
}

#[test]
fn mixed_signs() {
    assert_eq!(sum(&[i32::MAX, 5, -2]), 2_147_483_650);
}

#[test]
fn negatives() {
    assert_eq!(sum(&[-7, -2]), -9);
}

#[test]
fn nonempty_zero() {
    assert_eq!(sum(&[-9, 9]), 0);
}
