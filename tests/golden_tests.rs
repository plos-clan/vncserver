use vncserver::encoding::*;

#[test]
fn encoding_golden_fixtures() {
    let encodings = [
        (ENCODING_RAW, "raw"),
        (ENCODING_ZLIB, "zlib"),
        (ENCODING_ZRLE, "zrle"),
        (ENCODING_TIGHT, "tight"),
        (ENCODING_TIGHTPNG, "tightpng"),
    ];
    let frames = [(64, 64), (100, 75)];
    for ((encoding, extension), (width, height)) in encodings
        .into_iter()
        .flat_map(|encoding| frames.map(|frame| (encoding, frame)))
    {
        let name = format!("frame_{width}x{height}");
        let input = std::fs::read(format!("tests/fixtures/{name}.rgba")).unwrap();
        let path = format!("tests/expected/linux/{name}.{extension}");
        let expected = std::fs::read(path).unwrap();
        let mut encoder = Encoder::default();
        encoder.select(&[encoding]);
        let mut output = Vec::new();
        let image = Image::new(&input, width, height).unwrap();
        encoder
            .encode(image, |rect| output.extend_from_slice(rect.data))
            .unwrap();
        assert_eq!(output, expected, "{name}.{extension}");
    }
}
