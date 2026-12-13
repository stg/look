use ruststep::ast::{DataSection, EntityInstance, Name, Parameter, Record};
use std::collections::HashMap;

enum LengthUnit {
    Metres(f64),
    Conversion(u64),
}

pub(super) fn metres_per_unit(section: &DataSection) -> Option<f64> {
    let mut contexts = Vec::new();
    let mut units = HashMap::new();
    let mut measures = HashMap::new();
    for entity in &section.entities {
        let (id, records) = match entity {
            EntityInstance::Simple { id, record } => (*id, std::slice::from_ref(record)),
            EntityInstance::Complex { id, subsuper } => (*id, subsuper.0.as_slice()),
        };
        if records.iter().any(|r| r.name == "LENGTH_UNIT") {
            units.insert(id, length_unit(records));
        }
        for record in records {
            let Parameter::List(values) = &record.parameter else {
                continue;
            };
            match (record.name.as_str(), values.as_slice()) {
                ("GLOBAL_UNIT_ASSIGNED_CONTEXT", [Parameter::List(references)])
                    if records.iter().all(|r| {
                        r.name != "GEOMETRIC_REPRESENTATION_CONTEXT"
                            || matches!(&r.parameter, Parameter::List(p) if matches!(p.as_slice(), [Parameter::Integer(3)]))
                    }) =>
                {
                    contexts.push(references);
                }
                ("LENGTH_MEASURE_WITH_UNIT" | "MEASURE_WITH_UNIT",
                    [Parameter::Typed { keyword, parameter }, Parameter::Ref(Name::Entity(unit))])
                    if keyword == "LENGTH_MEASURE" =>
                {
                    let value = match parameter.as_ref() {
                        Parameter::Real(value) => *value,
                        Parameter::Integer(value) => *value as f64,
                        _ => continue,
                    };
                    measures.insert(id, (value, *unit));
                }
                _ => {}
            }
        }
    }

    let mut scale: Option<f64> = None;
    for references in contexts {
        for reference in references {
            let Parameter::Ref(Name::Entity(id)) = reference else {
                return None;
            };
            if !units.contains_key(id) {
                continue;
            }
            let metres = resolve(*id, &units, &measures)?;
            if scale.is_some_and(|known| (known - metres).abs() > known.max(metres) * 1e-10) {
                return None;
            }
            scale = Some(metres);
        }
    }
    scale
}

fn resolve(
    mut unit: u64,
    units: &HashMap<u64, Option<LengthUnit>>,
    measures: &HashMap<u64, (f64, u64)>,
) -> Option<f64> {
    let mut factor = 1.0;
    for _ in 0..=measures.len() {
        match units.get(&unit)?.as_ref()? {
            LengthUnit::Metres(metres) => {
                let result = factor * metres;
                return (result.is_finite() && result > 0.0).then_some(result);
            }
            LengthUnit::Conversion(measure) => {
                let (amount, base) = *measures.get(measure)?;
                if !amount.is_finite() || amount <= 0.0 {
                    return None;
                }
                factor *= amount;
                unit = base;
            }
        }
    }
    None
}

fn length_unit(records: &[Record]) -> Option<LengthUnit> {
    for record in records {
        let Parameter::List(values) = &record.parameter else {
            continue;
        };
        match (record.name.as_str(), values.as_slice()) {
            ("SI_UNIT", [prefix, Parameter::Enumeration(name)]) if name == "METRE" => {
                let power = match prefix {
                    Parameter::NotProvided => 0,
                    Parameter::Enumeration(prefix) => match prefix.as_str() {
                        "EXA" => 18,
                        "PETA" => 15,
                        "TERA" => 12,
                        "GIGA" => 9,
                        "MEGA" => 6,
                        "KILO" => 3,
                        "HECTO" => 2,
                        "DECA" => 1,
                        "DECI" => -1,
                        "CENTI" => -2,
                        "MILLI" => -3,
                        "MICRO" => -6,
                        "NANO" => -9,
                        "PICO" => -12,
                        "FEMTO" => -15,
                        "ATTO" => -18,
                        _ => return None,
                    },
                    _ => return None,
                };
                return Some(LengthUnit::Metres(10.0_f64.powi(power)));
            }
            ("CONVERSION_BASED_UNIT", [_, Parameter::Ref(Name::Entity(measure))]) => {
                return Some(LengthUnit::Conversion(*measure));
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::part21;

    fn scale(entities: &str) -> Option<f64> {
        let exchange = part21::parse(&format!(
            "ISO-10303-21; HEADER; ENDSEC; DATA; {entities} ENDSEC; END-ISO-10303-21;"
        ))
        .unwrap();
        metres_per_unit(&exchange.data[0])
    }

    #[test]
    fn conversion_uses_the_units_assigned_to_the_context() {
        let definitions = "
            #1=(LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.));
            #2=LENGTH_MEASURE_WITH_UNIT(LENGTH_MEASURE(25.4),#1);
            #3=(CONVERSION_BASED_UNIT('INCH',#2) LENGTH_UNIT() NAMED_UNIT(*));
            #4=(GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#3))
                REPRESENTATION_CONTEXT('',''));
        ";
        assert!((scale(definitions).unwrap() - 0.0254).abs() < 1e-12);
        let conflicting = format!(
            "{definitions}
            #5=(GEOMETRIC_REPRESENTATION_CONTEXT(3) GLOBAL_UNIT_ASSIGNED_CONTEXT((#1))
                REPRESENTATION_CONTEXT('',''));"
        );
        assert_eq!(scale(&conflicting), None);
    }
}
