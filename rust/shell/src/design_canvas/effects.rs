use super::*;

// Split only between effects. Commas in rgba() and spaces in drop-shadow()
// belong to the same effect and must survive edits to a neighbouring one.
fn parts(value: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    value
        .split(move |ch: char| {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0 && (ch == separator || (separator == ' ' && ch.is_whitespace()))
        })
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != "none")
}

fn color(value: &str) -> Option<Color> {
    if value.starts_with('#') {
        return rune::color::hex(value);
    }
    let rgb = value
        .strip_prefix("rgba(")
        .or_else(|| value.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let mut channels = rgb.split([',', '/', ' ']).filter(|s| !s.is_empty());
    let mut channel = || channels.next()?.parse::<u8>().ok();
    let rgb = format!("#{:02x}{:02x}{:02x}", channel()?, channel()?, channel()?);
    let alpha = channels.next().and_then(ratio).unwrap_or(1.0);
    Some(crate::theme::c(&rgb).alpha(alpha.clamp(0.0, 1.0)))
}

fn ratio(value: &str) -> Option<f32> {
    if let Some(percent) = value.strip_suffix('%') {
        Some(parse_px(percent)? / 100.0)
    } else {
        parse_px(value)
    }
}

pub(super) fn shadows(value: &str) -> Vec<rune::Shadow> {
    parts(value, ',')
        .filter_map(|entry| {
            let mut lengths = parts(entry, ' ').filter_map(parse_px);
            Some(rune::Shadow {
                x: lengths.next()?,
                y: lengths.next()?,
                blur: lengths.next().unwrap_or(0.0).max(0.0),
                spread: lengths.next().unwrap_or(0.0),
                color: parts(entry, ' ')
                    .find_map(color)
                    .unwrap_or(crate::theme::c("#000000")),
                inset: entry.split_whitespace().any(|word| word == "inset"),
            })
        })
        .collect()
}

pub(super) fn filters(value: &str, css: &mut InlineStyle) {
    css.blur = 0.0;
    css.filters.clear();
    for entry in parts(value, ' ') {
        let Some((name, arg)) = entry.strip_suffix(')').and_then(|s| s.split_once('(')) else {
            continue;
        };
        match name {
            "blur" => css.blur = parse_px(arg).unwrap_or(0.0).max(0.0),
            _ => css.filters.extend(color_filters::Filter::parse(name, arg)),
        }
    }
}

pub(super) fn edit(field: &str, number: f64, style: &str) -> (&'static str, String) {
    let shadow = matches!(field, "Shadow" | "Inner shadow");
    let inset = field == "Inner shadow";
    let property = if shadow { "box-shadow" } else { "filter" };
    let separator = if shadow { ',' } else { ' ' };
    let current = style
        .split(';')
        .rev()
        .filter_map(|s| s.split_once(':'))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(property))
        .map_or("", |(_, value)| value);
    let mut entries: Vec<_> = parts(current, separator).map(str::to_owned).collect();
    let function = color_filters::function(field);
    let index = entries.iter().position(|entry| {
        if shadow {
            entry.split_whitespace().any(|part| part == "inset") == inset
        } else {
            entry
                .split_once('(')
                .is_some_and(|(key, _)| key == function.unwrap_or("blur"))
        }
    });
    let radius = number.clamp(0.0, 256.0);
    let replacement = if let Some(name) = function {
        let amount = color_filters::limit(field, number as f32);
        let unit = if name == "hue-rotate" { "deg" } else { "%" };
        (amount != color_filters::initial(field)).then(|| format!("{name}({amount}{unit})"))
    } else if radius == 0.0 {
        None
    } else if field == "Blur" {
        Some(format!("blur({radius}px)"))
    } else {
        let mut tokens = index
            .map(|i| {
                parts(&entries[i], ' ')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                let mut defaults = vec!["0px".into(), "4px".into(), "#00000040".into()];
                if inset {
                    defaults.insert(0, "inset".into());
                }
                defaults
            });
        let mut lengths = tokens
            .iter()
            .enumerate()
            .filter(|(_, t)| parse_px(t).is_some())
            .map(|(i, _)| i);
        let second = lengths.nth(1);
        let third = lengths.next();
        let value = format!("{radius}px");
        if let Some(i) = third {
            tokens[i] = value;
        } else if let Some(i) = second {
            tokens.insert(i + 1, value);
        }
        Some(tokens.join(" "))
    };
    if let Some(i) = index {
        entries.remove(i);
    }
    if let Some(value) = replacement {
        entries.insert(index.unwrap_or(entries.len()), value);
    }
    let value = if entries.is_empty() {
        "none".into()
    } else {
        entries.join(if shadow { ", " } else { " " })
    };
    (property, value)
}

#[test]
fn effect_edits_preserve_other_shadows_and_filters() {
    let outer = "2px 4px 8px 1px rgba(10, 20, 30, 0.4)";
    let (_, both) = edit("Inner shadow", 12.0, &format!("box-shadow:{outer}"));
    let parsed = shadows(&both);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].color.a, 0.4);
    assert!(parsed[1].inset);
    assert_eq!(parsed[1].blur, 12.0);
    assert_eq!(
        edit("Inner shadow", 0.0, &format!("box-shadow:{both}")).1,
        outer
    );
    let original = "contrast(90%) drop-shadow(0 2px 3px #fff) brightness(80%)";
    let (_, next) = edit("Blur", 4.0, &format!("filter:{original}"));
    let style = format!("filter:{next}");
    let css = parse_inline_style(&style);
    assert_eq!(css.filters[1].amount, 80.0);
    assert_eq!(
        edit("Contrast", 100.0, &style).1,
        "drop-shadow(0 2px 3px #fff) brightness(80%) blur(4px)"
    );
    assert_eq!(
        edit("Grayscale", 65.0, &style).1,
        format!("{next} grayscale(65%)")
    );
    assert_eq!(css.blur, 4.0);
    assert_eq!(edit("Blur", 0.0, &style).1, original);
}
