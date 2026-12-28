//! Vectors in small whole numbers, and how far these are off.

use super::UnitVector;

/// Products that fit an `i32` when added up, and that the compiler can compute at once.
const LANES: usize = 128;
/// The largest number of a copy.
const LARGEST: f32 = 127.0;
/// The same for a query, which is only made once and can be more exact.
const LARGEST_OF_QUERY: f32 = 16_383.0;

#[allow(clippy::cast_possible_truncation)]
fn length(numbers: impl Iterator<Item = f32>) -> f32 {
    let square: f64 = numbers.map(|number| f64::from(number).powi(2)).sum();
    // Rounded up, since it is used for a bound.
    (square.sqrt() * (1.0 + 1e-6)) as f32
}

/// The average of some vectors. What a scope has in common is then not part of its copy, which
/// is more exact for what is left.
pub fn average(vectors: &[Vec<f32>], dimension: usize) -> Vec<f32> {
    let mut center = vec![0.0; dimension];
    #[allow(clippy::cast_precision_loss)]
    let share = 1.0 / vectors.len().max(1) as f32;
    for vector in vectors {
        for (sum, number) in center.iter_mut().zip(vector) {
            *sum += number * share;
        }
    }
    center
}

/// A query in whole numbers.
pub struct Rounded {
    numbers: Vec<i16>,
    scale: f32,
    /// How far this is from the query.
    error: f32,
    /// Its product with the center of the scope.
    center: f32,
    /// How far floating-point sums can be off.
    margin: f32,
}

impl Rounded {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    pub fn new(UnitVector(query): &UnitVector, center: &[f32]) -> Self {
        let largest = query.iter().fold(0.0_f32, |most, number| most.max(number.abs()));
        let scale = largest / LARGEST_OF_QUERY;
        let numbers: Vec<_> = query.iter().map(|number| (number / scale).round() as i16).collect();
        let off = query.iter().zip(&numbers).map(|(exact, near)| exact - f32::from(*near) * scale);
        let error = length(off);
        // Each of the 16 sums of an exact comparison has one term of 16, and is then added.
        // The rest is for the few steps with numbers of at most about 1.
        let margin = (query.len() / 16 + 64) as f32 * f32::EPSILON;
        let products = query.iter().zip(center).map(|(a, b)| f64::from(*a) * f64::from(*b));
        let center = products.sum::<f64>() as f32;
        Self { numbers, scale, error, center, margin }
    }

    fn product(&self, copy: &[i8]) -> i64 {
        let sum = |left: &[i16], right: &[i8]| -> i64 {
            let products = left.iter().zip(right).map(|(a, b)| i32::from(*a) * i32::from(*b));
            i64::from(products.sum::<i32>())
        };
        // Arrays of a known length let the compiler use vector instructions for all of it.
        let (left, left_rest) = self.numbers.as_chunks::<LANES>();
        let (right, right_rest) = copy.as_chunks::<LANES>();
        let parts = left.iter().zip(right).map(|(left, right)| sum(left, right));
        parts.sum::<i64>() + sum(left_rest, right_rest)
    }

    /// The most that the similarity of the query and a vector can be, from the copy of the
    /// vector. The query has length 1. See decision 0016 for why this is a bound.
    #[allow(clippy::cast_precision_loss)]
    pub fn most(&self, copy: &[i8], fit: &Fit) -> f32 {
        let near = self.product(copy) as f32 * self.scale * fit.scale;
        let of_query = self.error * fit.length;
        self.center + near + fit.error + of_query + self.margin
    }
}

/// How the numbers of a copy relate to its vector.
#[derive(Debug, Clone, Copy)]
pub struct Fit {
    scale: f32,
    /// The length of the copy, and how far it is from the vector.
    length: f32,
    error: f32,
}

impl Fit {
    /// Adds the copy of a vector to `numbers`: what is left of it without the center.
    #[allow(clippy::cast_possible_truncation)]
    pub fn copy(vector: &[f32], center: &[f32], numbers: &mut Vec<i8>) -> Self {
        let left = || vector.iter().zip(center).map(|(all, common)| all - common);
        let largest = left().fold(0.0_f32, |most, number| most.max(number.abs()));
        let scale = (largest / LARGEST).max(f32::MIN_POSITIVE);
        let start = numbers.len();
        numbers.extend(left().map(|number| (number / scale).round() as i8));
        let copy = numbers.get(start..).unwrap_or_default();
        let near = || copy.iter().map(|number| f32::from(*number) * scale);
        let error = length(left().zip(near()).map(|(exact, near)| exact - near));
        Self { scale, length: length(near()), error }
    }
}
