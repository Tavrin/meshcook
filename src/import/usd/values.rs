//! USD values as plain numbers, whatever precision the file chose.

use openusd::usd::{Attribute, AttributeQuery, Prim, TimeCode};
use openusd::vt::Value;

/// The value at the first moment, or the one for all times.
pub(super) fn first(attribute: &Attribute) -> Option<Value> {
    at(attribute, TimeCode::EARLIEST)
}

/// The value beside the ones over time: how things are when nothing plays.
pub(super) fn resting(attribute: &Attribute) -> Option<Value> {
    attribute.get::<Value>().ok().flatten().and_then(present)
}

/// The value at one moment. Who needs many asks a query, see [`over`].
pub(super) fn at(attribute: &Attribute, time: TimeCode) -> Option<Value> {
    attribute
        .get_at::<Value>(time)
        .ok()
        .flatten()
        .and_then(present)
}

/// The value at one of many moments. Binary files unpack all samples of an
/// attribute each time it is asked; the query does so once.
pub(super) fn over(query: &AttributeQuery, time: TimeCode) -> Option<Value> {
    query.get_at::<Value>(time).ok().flatten().and_then(present)
}

fn present(value: Value) -> Option<Value> {
    (!matches!(value, Value::ValueBlock | Value::None)).then_some(value)
}

/// [`first`] of the attribute called `name`.
pub(super) fn of(prim: &Prim, name: &str) -> Option<Value> {
    first(&prim.attribute(name))
}

/// The memory of a value and of what is read from it, about.
pub(super) fn weight(value: &Value) -> usize {
    /// Texts lie apart from the list that holds them.
    const TEXT: usize = 48;
    let size = match value {
        Value::String(v) => v.len(),
        Value::Token(v) => v.as_str().len(),
        Value::StringVec(v) => v.iter().map(|v| v.len() + TEXT).sum(),
        Value::TokenVec(v) => v.iter().map(|v| v.as_str().len() + TEXT).sum(),
        Value::Int64ListOp(v) => v.iter().count() * 8,
        Value::UcharVec(v) => v.len() * 4,
        Value::IntVec(v) => size_of_val(&**v),
        Value::UintVec(v) => size_of_val(&**v) * 2,
        Value::Int64Vec(v) => size_of_val(&**v),
        Value::Uint64Vec(v) => size_of_val(&**v),
        Value::HalfVec(v) => size_of_val(&**v) * 2,
        Value::FloatVec(v) => size_of_val(&**v),
        Value::DoubleVec(v) => size_of_val(&**v),
        Value::QuathVec(v) => size_of_val(&**v) * 2,
        Value::QuatfVec(v) => size_of_val(&**v),
        Value::QuatdVec(v) => size_of_val(&**v),
        Value::Vec2hVec(v) => size_of_val(&**v) * 2,
        Value::Vec2fVec(v) => size_of_val(&**v),
        Value::Vec2dVec(v) => size_of_val(&**v),
        Value::Vec3hVec(v) => size_of_val(&**v) * 2,
        Value::Vec3fVec(v) => size_of_val(&**v),
        Value::Vec3dVec(v) => size_of_val(&**v),
        Value::Vec4hVec(v) => size_of_val(&**v) * 2,
        Value::Vec4fVec(v) => size_of_val(&**v),
        Value::Vec4dVec(v) => size_of_val(&**v),
        Value::Matrix4dVec(v) => size_of_val(&**v),
        // Nothing else is read as a list.
        _ => 0,
    };
    size + 64
}

/// A single number.
pub(super) fn number(value: &Value) -> Option<f64> {
    numbers(value)?.first().copied()
}

/// The parts of a single value: a number, a vector, a quaternion as x, y, z
/// and w, or a matrix row by row.
pub(super) fn numbers(value: &Value) -> Option<Vec<f64>> {
    let half = |v: &[f32]| v.iter().map(|v| f64::from(*v)).collect::<Vec<_>>();
    Some(match value {
        Value::Bool(v) => vec![f64::from(u8::from(*v))],
        Value::Uchar(v) => vec![f64::from(*v)],
        Value::Int(v) => vec![f64::from(*v)],
        Value::Uint(v) => vec![f64::from(*v)],
        Value::Int64(v) => vec![*v as f64],
        Value::Uint64(v) => vec![*v as f64],
        Value::Half(v) => vec![f64::from(*v)],
        Value::Float(v) => vec![f64::from(*v)],
        Value::Double(v) => vec![*v],
        Value::TimeCode(v) => vec![v.0],
        Value::Vec2h(v) => half(&[v.x.into(), v.y.into()]),
        Value::Vec2f(v) => half(&[v.x, v.y]),
        Value::Vec2d(v) => vec![v.x, v.y],
        Value::Vec2i(v) => vec![v.x.into(), v.y.into()],
        Value::Vec3h(v) => half(&[v.x.into(), v.y.into(), v.z.into()]),
        Value::Vec3f(v) => half(&[v.x, v.y, v.z]),
        Value::Vec3d(v) => vec![v.x, v.y, v.z],
        Value::Vec3i(v) => vec![v.x.into(), v.y.into(), v.z.into()],
        Value::Vec4h(v) => half(&[v.x.into(), v.y.into(), v.z.into(), v.w.into()]),
        Value::Vec4f(v) => half(&[v.x, v.y, v.z, v.w]),
        Value::Vec4d(v) => vec![v.x, v.y, v.z, v.w],
        Value::Vec4i(v) => vec![v.x.into(), v.y.into(), v.z.into(), v.w.into()],
        Value::Quath(v) => half(&[v.x.into(), v.y.into(), v.z.into(), v.w.into()]),
        Value::Quatf(v) => half(&[v.x, v.y, v.z, v.w]),
        Value::Quatd(v) => vec![v.x, v.y, v.z, v.w],
        Value::Matrix4d(v) => v.0.to_vec(),
        _ => return None,
    })
}

/// A vector of a fixed length.
pub(super) fn vector<const N: usize>(value: &Value) -> Option<[f64; N]> {
    numbers(value)?.first_chunk::<N>().copied()
}

/// A list of numbers.
pub(super) fn floats(value: Value) -> Option<Vec<f32>> {
    Some(match value {
        Value::FloatVec(v) => v,
        Value::HalfVec(v) => v.into_iter().map(f32::from).collect(),
        Value::DoubleVec(v) => v.into_iter().map(|v| v as f32).collect(),
        value => vec![number(&value)? as f32],
    })
}

/// A list of whole numbers; -1 for what does not fit.
/// All numbers of a list, also those in pairs.
pub(super) fn doubles(value: Value) -> Option<Vec<f64>> {
    Some(match value {
        Value::DoubleVec(v) => v.to_vec(),
        Value::Vec2dVec(v) => v.iter().flat_map(|v| [v.x, v.y]).collect(),
        other => floats(other)?.into_iter().map(f64::from).collect(),
    })
}

pub(super) fn integers(value: Value) -> Option<Vec<i32>> {
    fn all<T: TryInto<i32>>(values: Vec<T>) -> Vec<i32> {
        let small = |v: T| v.try_into().unwrap_or(-1);
        values.into_iter().map(small).collect()
    }
    Some(match value {
        Value::IntVec(v) => v,
        Value::UintVec(v) => all(v),
        Value::Int64Vec(v) => all(v),
        Value::Uint64Vec(v) => all(v),
        Value::UcharVec(v) => all(v),
        Value::Int(v) => vec![v],
        _ => return None,
    })
}

/// A list of the numbers that name the copies of an instancer. They may be
/// larger than those that count something.
pub(super) fn longs(value: Value) -> Option<Vec<i64>> {
    Some(match value {
        Value::Int64Vec(v) => v,
        // What does not fit wraps around, and still names one copy.
        Value::Uint64Vec(v) => v.into_iter().map(|v| v as i64).collect(),
        Value::UintVec(v) => v.into_iter().map(i64::from).collect(),
        Value::Int64ListOp(v) => v.flatten(),
        Value::Int64(v) => vec![v],
        value => integers(value)?.into_iter().map(i64::from).collect(),
    })
}

pub(super) fn vectors2(value: Value) -> Option<Vec<[f32; 2]>> {
    Some(match value {
        Value::Vec2fVec(v) => v.into_iter().map(|v| [v.x, v.y]).collect(),
        Value::Vec2hVec(v) => v.into_iter().map(|v| [v.x.into(), v.y.into()]).collect(),
        Value::Vec2dVec(v) => v.into_iter().map(|v| [v.x as f32, v.y as f32]).collect(),
        // Coordinates in space; the third is almost always unused.
        Value::Vec3fVec(v) => v.into_iter().map(|v| [v.x, v.y]).collect(),
        value => vec![vector::<2>(&value)?.map(|v| v as f32)],
    })
}

pub(super) fn vectors3(value: Value) -> Option<Vec<[f32; 3]>> {
    Some(match value {
        Value::Vec3fVec(v) => v.into_iter().map(|v| [v.x, v.y, v.z]).collect(),
        Value::Vec3hVec(v) => v
            .into_iter()
            .map(|v| [v.x.into(), v.y.into(), v.z.into()])
            .collect(),
        Value::Vec3dVec(v) => v
            .into_iter()
            .map(|v| [v.x as f32, v.y as f32, v.z as f32])
            .collect(),
        value => vec![vector::<3>(&value)?.map(|v| v as f32)],
    })
}

/// Vectors of three or four; the fourth is 1 where there is none.
pub(super) fn colors(value: Value) -> Option<Vec<[f32; 4]>> {
    Some(match value {
        Value::Vec4fVec(v) => v.into_iter().map(|v| [v.x, v.y, v.z, v.w]).collect(),
        Value::Vec4hVec(v) => v
            .into_iter()
            .map(|v| [v.x.into(), v.y.into(), v.z.into(), v.w.into()])
            .collect(),
        Value::Vec4dVec(v) => v
            .into_iter()
            .map(|v| [v.x as f32, v.y as f32, v.z as f32, v.w as f32])
            .collect(),
        Value::Vec4f(v) => vec![[v.x, v.y, v.z, v.w]],
        value => vectors3(value)?
            .into_iter()
            .map(|[r, g, b]| [r, g, b, 1.0])
            .collect(),
    })
}

/// Quaternions as x, y, z and w.
pub(super) fn quaternions(value: Value) -> Option<Vec<[f32; 4]>> {
    Some(match value {
        Value::QuatfVec(v) => v.into_iter().map(|v| [v.x, v.y, v.z, v.w]).collect(),
        Value::QuathVec(v) => v
            .into_iter()
            .map(|v| [v.x.into(), v.y.into(), v.z.into(), v.w.into()])
            .collect(),
        Value::QuatdVec(v) => v
            .into_iter()
            .map(|v| [v.x as f32, v.y as f32, v.z as f32, v.w as f32])
            .collect(),
        _ => return None,
    })
}

/// Matrices as `glam` has them: the rows USD writes are its columns.
pub(super) fn matrices(value: Value) -> Option<Vec<glam::DMat4>> {
    Some(match value {
        Value::Matrix4dVec(v) => v
            .iter()
            .map(|m| glam::DMat4::from_cols_array(&m.0))
            .collect(),
        Value::Matrix4d(m) => vec![glam::DMat4::from_cols_array(&m.0)],
        _ => return None,
    })
}

/// A word or a list of words.
pub(super) fn words(value: Value) -> Option<Vec<String>> {
    Some(match value {
        Value::Token(v) => vec![v.as_str().to_owned()],
        Value::String(v) => vec![v],
        Value::TokenVec(v) => v.iter().map(|v| v.as_str().to_owned()).collect(),
        Value::StringVec(v) => v,
        _ => return None,
    })
}

/// The first of [`words`].
pub(super) fn first_word(value: &Value) -> Option<String> {
    match value {
        Value::Token(v) => Some(v.as_str().to_owned()),
        Value::String(v) => Some(v.clone()),
        Value::TokenVec(v) => v.first().map(|v| v.as_str().to_owned()),
        Value::StringVec(v) => v.first().cloned(),
        _ => None,
    }
}

/// The first word of a property.
pub(super) fn word(prim: &Prim, name: &str) -> Option<String> {
    first_word(&of(prim, name)?)
}

pub(super) fn truth(prim: &Prim, name: &str) -> Option<bool> {
    number(&of(prim, name)?).map(|v| v != 0.0)
}
