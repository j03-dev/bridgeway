#[cfg(feature = "gtk-ui")]
fn main() {
    use bridgeway_proto::CastKind;
    use bridgeway_viewer::{WindowOffer, gtk_ui};

    let value = |name: &str| {
        std::env::args()
            .skip(1)
            .collect::<Vec<_>>()
            .windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let parse_required = |name: &str| value(name).ok_or_else(|| format!("missing {name}"));
    let parse = || -> Result<WindowOffer, String> {
        let kind = match value("--kind").as_deref().unwrap_or("window") {
            "window" => CastKind::Window,
            "screen" => CastKind::Screen,
            other => return Err(format!("invalid --kind: {other}")),
        };
        WindowOffer::new_with_kind(
            parse_required("--from")?,
            parse_required("--session")?,
            kind,
            parse_required("--title")?,
            parse_required("--width")?
                .parse()
                .map_err(|err| format!("invalid --width: {err}"))?,
            parse_required("--height")?
                .parse()
                .map_err(|err| format!("invalid --height: {err}"))?,
        )
        .map_err(|err| err.to_string())
    };
    let result = parse().and_then(gtk_ui::run);
    if let Err(err) = result {
        eprintln!("bridgeway-viewer: {err}");
        std::process::exit(1);
    }
}

#[cfg(not(feature = "gtk-ui"))]
fn main() {
    eprintln!("bridgeway-viewer was built without the optional gtk-ui feature");
    std::process::exit(1);
}
