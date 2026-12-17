const BASE83: &[u8] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz#$%*+,-.:;=?@[]^_{|}~";
const ALIKE: f64 = 0.5;

pub fn alike(a: &str, b: &str) -> bool {
    let (Some((size, first)), Some((other, second))) = (components(a), components(b)) else {
        return false;
    };
    if size != other {
        return false;
    }
    let (norm_a, norm_b) = (norm(&first), norm(&second));
    if norm_a == 0.0 || norm_b == 0.0 {
        return a == b;
    }
    let dot: f64 = first.iter().zip(&second).map(|(x, y)| x * y).sum();
    dot / (norm_a * norm_b) >= ALIKE
}

fn components(hash: &str) -> Option<(u32, Vec<f64>)> {
    let digits = hash
        .bytes()
        .map(|byte| {
            let at = BASE83.iter().position(|&digit| digit == byte)?;
            u32::try_from(at).ok()
        })
        .collect::<Option<Vec<u32>>>()?;
    let size = *digits.first()?;
    let count = usize::try_from((size % 9 + 1) * (size / 9 + 1)).ok()?;
    if digits.len() != 4 + 2 * count {
        return None;
    }
    let max = f64::from(digits[1] + 1) / 166.0;
    let ac = digits[6..]
        .chunks(2)
        .flat_map(|pair| {
            let value = pair[0] * 83 + pair[1];
            [value / 361, value / 19 % 19, value % 19]
        })
        .map(|digit| {
            let q = (f64::from(digit) - 9.0) / 9.0;
            q.signum() * q * q * max
        })
        .collect();
    Some((size, ac))
}

fn norm(vector: &[f64]) -> f64 {
    vector.iter().map(|x| x * x).sum::<f64>().sqrt()
}
