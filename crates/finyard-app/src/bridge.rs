//! 插件界面文件里的 `export global Bridge`：取类型、按类型把插件发来的 JSON 换成 Slint 的值（C4）。
//!
//! 只准 `int`、`float`、`bool`、`string`、`color`，以及由它们组成的结构和数组。核对是严格的：
//! 整数要是整数、结构的字段一个不能多一个不能少、颜色只认 `#RRGGBB` 和 `#RRGGBBAA`。
use std::collections::BTreeMap;

use i_slint_compiler::langtype::Type;
use i_slint_compiler::object_tree::PropertyVisibility;
use serde_json::Value as J;
use slint_interpreter::{ComponentDefinition, Value};

/// 一个界面文件的 `Bridge`。名字都按 Slint 的规矩归一成短横（`a_b` 就是 `a-b`）。
#[derive(Default)]
pub struct Bridge {
    /// 插件能设的属性（`in`、`in-out`）和类型。
    pub props: BTreeMap<String, Type>,
    /// 回调：名字和参数类型。
    pub callbacks: BTreeMap<String, Vec<Type>>,
}

pub fn norm(name: &str) -> String {
    name.replace('_', "-")
}

/// 取 `Bridge`。用了不准用的类型算「界面文件有错」，每处一条，写明是哪个属性。
pub fn read(def: &ComponentDefinition, file: &str) -> Result<Bridge, Vec<String>> {
    let mut b = Bridge::default();
    let mut errors = vec![];
    let Some(items) = def.global_properties_and_callbacks("Bridge") else {
        return Err(vec![format!("{file}:1:1 没有导出 global Bridge")]);
    };
    for (name, (ty, vis)) in items {
        let name = norm(&name);
        match &ty {
            Type::Callback(f) => {
                let bad: Vec<String> = f.args.iter().filter(|t| !allowed(t)).map(|t| t.to_string()).collect();
                if !bad.is_empty() {
                    errors.push(format!(
                        "{file}:1:1 Bridge.{name} 的参数类型 {} 不准用（只准 int、float、bool、string、color 和由它们组成的结构、数组）",
                        bad.join("、")
                    ));
                } else if f.return_type != Type::Void {
                    errors.push(format!("{file}:1:1 Bridge.{name} 不准有返回值：回调没有返回值，要回结果就写一个属性回来"));
                } else {
                    b.callbacks.insert(name, f.args.clone());
                }
            }
            // 插件自己的函数只在界面文件里用，不走协议
            Type::Function(_) => {}
            t if !allowed(t) => errors.push(format!(
                "{file}:1:1 Bridge.{name} 的类型 {t} 不准用（只准 int、float、bool、string、color 和由它们组成的结构、数组）"
            )),
            _ if matches!(vis, PropertyVisibility::Input | PropertyVisibility::InOut) => {
                b.props.insert(name, ty);
            }
            // out 和私有的属性插件设不了，当作不在 Bridge 里
            _ => {}
        }
    }
    if errors.is_empty() { Ok(b) } else { Err(errors) }
}

fn allowed(t: &Type) -> bool {
    match t {
        Type::Int32 | Type::Float32 | Type::Bool | Type::String | Type::Color => true,
        Type::Array(e) => allowed(e),
        Type::Struct(s) => s.fields.values().all(allowed),
        _ => false,
    }
}

/// 按类型换成 Slint 的值。不对就返回说明，调用方整条丢掉。
pub fn to_value(t: &Type, v: &J) -> Result<Value, String> {
    match (t, v) {
        (Type::Int32, J::Number(n)) => match n.as_i64() {
            Some(i) if i32::try_from(i).is_ok() => Ok(Value::Number(i as f64)),
            _ => Err(format!("{n} 不是 int")),
        },
        (Type::Float32, J::Number(n)) => n.as_f64().filter(|f| f.is_finite()).map(Value::Number).ok_or_else(|| format!("{n} 不是 float")),
        (Type::Bool, J::Bool(b)) => Ok(Value::Bool(*b)),
        (Type::String, J::String(s)) => Ok(Value::String(s.as_str().into())),
        (Type::Color, J::String(s)) => color(s)
            .map(|c| Value::Brush(slint::Brush::SolidColor(c)))
            .ok_or_else(|| format!("{s:?} 不是 #RRGGBB 或 #RRGGBBAA")),
        (Type::Array(e), J::Array(a)) => {
            let rows = a.iter().map(|x| to_value(e, x)).collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Model(slint::ModelRc::new(slint::VecModel::from(rows))))
        }
        (Type::Struct(s), J::Object(o)) => {
            let mut fields = BTreeMap::new();
            for (k, x) in o {
                let k = norm(k);
                let ft = s.fields.get(k.as_str()).ok_or_else(|| format!("结构里没有字段 {k}"))?;
                fields.insert(k, to_value(ft, x)?);
            }
            if let Some(miss) = s.fields.keys().find(|k| !fields.contains_key(k.as_str())) {
                return Err(format!("结构少了字段 {miss}"));
            }
            Ok(Value::Struct(fields.into_iter().collect()))
        }
        (t, v) => Err(format!("要的是 {t}，来的是 {}", kind(v))),
    }
}

fn kind(v: &J) -> &'static str {
    match v {
        J::Null => "null",
        J::Bool(_) => "bool",
        J::Number(_) => "数",
        J::String(_) => "字符串",
        J::Array(_) => "数组",
        J::Object(_) => "对象",
    }
}

fn color(s: &str) -> Option<slint::Color> {
    let h = s.strip_prefix('#')?;
    if !(h.len() == 6 || h.len() == 8) || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    let (rgb, a) = if h.len() == 6 { (n, 255) } else { (n >> 8, n & 0xff) };
    Some(slint::Color::from_argb_u8(a as u8, (rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

/// Slint 的值换回 JSON（测试命令 `get` 用）。
pub fn to_json(v: &Value) -> J {
    use slint::Model;
    match v {
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => J::from(*n as i64),
        Value::Number(n) => serde_json::Number::from_f64(*n).map_or(J::Null, J::Number),
        Value::Bool(b) => J::Bool(*b),
        Value::String(s) => J::String(s.to_string()),
        Value::Brush(b) => {
            let c = b.color();
            J::String(if c.alpha() == 255 {
                format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
            } else {
                format!("#{:02x}{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue(), c.alpha())
            })
        }
        Value::Model(m) => J::Array(m.iter().map(|x| to_json(&x)).collect()),
        Value::Struct(s) => J::Object(s.iter().map(|(k, x)| (k.to_string(), to_json(x))).collect()),
        _ => J::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_conversion() {
        assert!(to_value(&Type::Int32, &json!(3)).is_ok());
        assert!(to_value(&Type::Int32, &json!(3.5)).is_err());
        assert!(to_value(&Type::Int32, &json!(1u64 << 40)).is_err());
        assert!(to_value(&Type::Int32, &json!("3")).is_err());
        assert!(to_value(&Type::Float32, &json!(3)).is_ok());
        assert!(to_value(&Type::Bool, &json!(1)).is_err());
        assert!(to_value(&Type::String, &json!(null)).is_err());
        assert!(to_value(&Type::Color, &json!("#0d6e66")).is_ok());
        assert!(to_value(&Type::Color, &json!("#0d6e6680")).is_ok());
        assert!(to_value(&Type::Color, &json!("red")).is_err());
        let arr = Type::Array(std::sync::Arc::new(Type::Int32));
        assert!(to_value(&arr, &json!([1, 2])).is_ok());
        assert!(to_value(&arr, &json!([1, "x"])).is_err());
        assert_eq!(to_json(&to_value(&Type::Color, &json!("#0D6E66")).unwrap()), json!("#0d6e66"));
    }
}
