use ceri_engine::{Document, Size, Stylesheet, layout};

#[test]
fn groups_keep_header_body_footer_order_and_stable_rows_after_moves() {
    let mut document = Document::parse(include_str!("fixtures/table-group-order.html")).unwrap();
    let stylesheet = Stylesheet::parse(&document.style_text()).unwrap();
    let ids =
        ["table", "a", "b", "b1", "b2"].map(|name| document.find_element_by_id(name).unwrap());
    let [table, a, b, b1, b2] = ids;
    let check = |document: &Document, names: [&str; 6]| {
        let view = layout(
            document,
            &stylesheet,
            Size {
                width: 360.0,
                height: 240.0,
            },
        );
        let ys = names.map(|name| {
            let node = document.find_element_by_id(name).unwrap();
            let mut boxes = vec![&view.root];
            while let Some(layout) = boxes.pop() {
                if layout.node == node {
                    return layout.rect.y;
                }
                boxes.extend(layout.children.iter().map(|child| child.as_ref()));
            }
            panic!("row {name} has no box")
        });
        assert!(
            ys.windows(2).all(|pair| pair[0] < pair[1]),
            "{names:?}: {ys:?}"
        );
    };
    check(&document, ["head1", "a1", "a2", "b1", "b2", "foot1"]);
    document.insert_before(table, b, Some(a)).unwrap();
    check(&document, ["head1", "b1", "b2", "a1", "a2", "foot1"]);
    document.insert_before(b, b2, Some(b1)).unwrap();
    check(&document, ["head1", "b2", "b1", "a1", "a2", "foot1"]);
}
