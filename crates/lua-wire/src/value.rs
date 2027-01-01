//! Scalars and the graph of a table.
use super::{Malformed, Read, Reader, Writer};
use risunest_lua_engine::{Js, Node, Prototype, Scalar, ValueLimits, VariableValue};

pub fn put_scalar<'t>(out: &mut Writer<'t, '_>, value: &'t Scalar) {
    match value {
        Scalar::Nil => out.u8(0),
        Scalar::Boolean(value) => out.u8(1 + u8::from(*value)),
        Scalar::Number(value) => { out.u8(3); out.f64(*value); }
        Scalar::String(value) => { out.u8(4); out.text(value); }
        Scalar::Other => out.u8(5),
    }
}

pub fn scalar(input: &mut Reader<'_>) -> Read<Scalar> {
    Ok(match input.u8()? {
        0 => Scalar::Nil,
        1 => Scalar::Boolean(false),
        2 => Scalar::Boolean(true),
        3 => Scalar::Number(input.f64()?),
        4 => Scalar::String(input.text()?),
        5 => Scalar::Other,
        _ => return Err(Malformed),
    })
}

pub fn put_scalars<'t>(out: &mut Writer<'t, '_>, values: &'t [Scalar]) {
    out.count(values.len());
    for value in values { put_scalar(out, value); }
}
pub fn scalars(input: &mut Reader<'_>) -> Read<Vec<Scalar>> { input.list(scalar) }

fn put_js<'t>(out: &mut Writer<'t, '_>, value: &'t Js, offset: usize) {
    match value {
        Js::Undefined => out.u8(0),
        Js::Null => out.u8(1),
        Js::Boolean(value) => out.u8(2 + u8::from(*value)),
        Js::Number(value) => { out.u8(4); out.f64(*value); }
        Js::Text(units) => { out.u8(5); out.units(units); }
        Js::Reference(node) => { out.u8(6); out.count(offset + node); }
        Js::Function => out.u8(7),
    }
}

fn js(input: &mut Reader<'_>) -> Read<Js> {
    Ok(match input.u8()? {
        0 => Js::Undefined,
        1 => Js::Null,
        2 => Js::Boolean(false),
        3 => Js::Boolean(true),
        4 => Js::Number(input.f64()?),
        5 => Js::Text(input.units()?),
        6 => Js::Reference(input.u32()? as usize),
        7 => Js::Function,
        _ => return Err(Malformed),
    })
}

/// The arguments or the answer of one call, with what they share.
pub fn put_values<'t>(out: &mut Writer<'t, '_>, values: &'t [VariableValue]) {
    // The arguments of one call stand on the same nodes, which are written once.
    let mut graphs: Vec<&'t [Node]> = Vec::new();
    let mut offsets = Vec::with_capacity(values.len());
    let mut total = 0;
    for value in values {
        let nodes = value.nodes();
        if graphs.last().is_none_or(|last| !std::ptr::eq(*last, nodes)) { graphs.push(nodes); total += nodes.len(); }
        offsets.push(total - nodes.len());
    }
    out.count(total);
    let mut offset = 0;
    for nodes in graphs {
        for node in nodes {
            match node {
                Node::Array(items) => {
                    out.u8(0);
                    out.count(items.len());
                    for item in items { put_js(out, item, offset); }
                }
                Node::Object { own, prototype } => {
                    match prototype {
                        Prototype::Builtin => out.u8(1),
                        Prototype::Null => out.u8(2),
                        Prototype::Value(value) => { out.u8(3); put_js(out, value, offset); }
                    }
                    out.count(own.len());
                    for (key, value) in own { out.units(key); put_js(out, value, offset); }
                }
            }
        }
        offset += nodes.len();
    }
    out.count(values.len());
    for (value, offset) in values.iter().zip(offsets) { put_js(out, value.root(), offset); }
}

pub fn values(input: &mut Reader<'_>, limits: ValueLimits) -> Read<Vec<VariableValue>> {
    let nodes = input.list(|input| {
        let prototype = match input.u8()? {
            0 => return Ok(Node::Array(input.list(js)?)),
            1 => Prototype::Builtin,
            2 => Prototype::Null,
            3 => Prototype::Value(js(input)?),
            _ => return Err(Malformed),
        };
        Ok(Node::Object { own: input.list(|input| Ok((input.units()?, js(input)?)))?, prototype })
    })?;
    let roots = input.list(js)?;
    VariableValue::from_graph(roots, nodes, limits).map_err(|_| Malformed)
}
