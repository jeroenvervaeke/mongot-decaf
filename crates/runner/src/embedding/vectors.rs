use sha2::{Digest, Sha256};

use super::Model;

/// Bytes of one SHA-256 digest; each block of 32 elements uses a new digest.
const BLOCK: usize = 32;

/// The Voyage response for a request: one vector per non-empty input, in order.
pub(super) fn respond(
    request: &serde_json::Value,
    model: &Model,
) -> Result<serde_json::Value, String> {
    let inputs = request
        .get("input")
        .and_then(serde_json::Value::as_array)
        .ok_or("input must be a list of strings")?;
    let dimensions = match request.get("output_dimension") {
        Some(d) => d
            .as_u64()
            .and_then(|d| usize::try_from(d).ok())
            .ok_or("output_dimension must be a positive integer")?,
        None => model.dimensions,
    };
    let dtype = request
        .get("output_dtype")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("float");
    let mut data = Vec::new();
    let mut tokens = 0;
    for input in inputs {
        let text = input.as_str().ok_or("input must be a list of strings")?;
        tokens += text.split_whitespace().count();
        if text.is_empty() {
            continue;
        }
        let vector = model
            .vectors
            .get(text)
            .cloned()
            .unwrap_or_else(|| hash_vector(text, dimensions));
        data.push(serde_json::json!({
            "object": "embedding",
            "embedding": encode(&vector, dtype)?,
            "index": data.len(),
        }));
    }
    Ok(serde_json::json!({
        "object": "list",
        "data": data,
        "model": request.get("model"),
        "usage": { "total_tokens": tokens },
    }))
}

/// The hash vector of `scenario-format.md`: element `i` is `(b - 127.5) / 127.5` with `b` byte
/// `i mod 32` of `SHA-256(text + "#" + i / 32)`, scaled to unit length.
pub fn hash_vector(text: &str, dimensions: usize) -> Vec<f64> {
    let mut vector = Vec::with_capacity(dimensions);
    for block in 0..dimensions.div_ceil(BLOCK) {
        let digest = Sha256::digest(format!("{text}#{block}").as_bytes());
        vector.extend(digest.iter().map(|b| (f64::from(*b) - 127.5) / 127.5));
    }
    vector.truncate(dimensions);
    let norm = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 {
        vector.iter_mut().for_each(|x| *x /= norm);
    }
    vector
}

fn encode(vector: &[f64], dtype: &str) -> Result<serde_json::Value, String> {
    match dtype {
        "float" => Ok(serde_json::json!(vector)),
        "int8" => Ok(serde_json::json!(
            vector
                .iter()
                .map(|x| quantize(*x))
                .collect::<Result<Vec<i8>, String>>()?
        )),
        other => Err(format!(
            "output_dtype {other} is not supported by the fake provider"
        )),
    }
}

/// A component in [-1, 1] as int8, the way Voyage scales its int8 output.
fn quantize(x: f64) -> Result<i8, String> {
    let scaled = (x * 127.0).round();
    format!("{scaled}")
        .parse::<i8>()
        .map_err(|e| format!("{x} does not quantize to int8: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_vectors_have_unit_length_and_are_stable() {
        let v = hash_vector("a red bicycle", 40);
        assert_eq!(v.len(), 40);
        assert!((v.iter().map(|x| x * x).sum::<f64>() - 1.0).abs() < 1e-12);
        assert_eq!(v, hash_vector("a red bicycle", 40));
        assert_ne!(v, hash_vector("a blue car", 40));
    }

    #[test]
    fn first_element_follows_the_formula() {
        let digest = Sha256::digest(b"t#0");
        let raw: Vec<f64> = digest
            .iter()
            .take(2)
            .map(|b| (f64::from(*b) - 127.5) / 127.5)
            .collect();
        let norm = raw.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert_eq!(
            hash_vector("t", 2),
            raw.iter().map(|x| x / norm).collect::<Vec<_>>()
        );
    }

    #[test]
    fn skips_empty_inputs_and_uses_fixed_vectors() {
        let model = Model {
            dimensions: 2,
            vectors: [("a".to_owned(), vec![1.0, 0.0])].into_iter().collect(),
        };
        let request = serde_json::json!({ "input": ["a", "", "b c"], "model": "voyage-4" });
        let response = respond(&request, &model).unwrap();
        assert_eq!(response["data"].as_array().unwrap().len(), 2);
        assert_eq!(
            response["data"][0]["embedding"],
            serde_json::json!([1.0, 0.0])
        );
        assert_eq!(response["data"][1]["index"], 1);
        assert_eq!(response["usage"]["total_tokens"], 3);
    }
}
