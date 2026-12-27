use blitz_traits::node_id::NodeId;
use core::str;
#[cfg(feature = "svg")]
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use markup5ever::{QualName, local_name, ns};
use parley::{
    FontContext, InlineBox, InlineBoxKind, LayoutContext, StyleProperty, TreeBuilder,
    WhiteSpaceCollapse,
};
use style::{
    computed_values::position::T as PositionProperty,
    data::ElementData as StyloElementData,
    shared_lock::StylesheetGuards,
    values::{
        computed::{Content, ContentItem, Display, Float, TextTransform},
        specified::box_::{DisplayInside, DisplayOutside},
    },
};
use thin_vec::ThinVec;

use crate::{
    BaseDocument, ElementData, Node, NodeData,
    layout::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC},
    node::{
        ListItemLayout, ListItemLayoutPosition, Marker, NodeFlags, NodeKind, SpecialElementData,
        TextBrush, TextInputData, TextLayout,
    },
    qual_name, stylo_to_parley,
    traversal::{iter_children, iter_children_and_pseudos},
};

use super::{
    damage::ALL_DAMAGE,
    list::{BULLET_FONT_FAMILY, collect_list_item_children},
    replaced::is_replaced_element,
    table::build_table_context,
};

const DUMMY_NAME: QualName = qual_name!("div", html);

#[derive(Clone)]
pub(crate) struct ConstructionTask {
    pub(crate) node_id: NodeId,
    pub(crate) data: ConstructionTaskData,
}

pub(crate) struct ConstructionTaskResult {
    pub(crate) node_id: NodeId,
    pub(crate) data: ConstructionTaskResultData,
}

#[derive(Clone)]
pub(crate) enum ConstructionTaskData {
    InlineLayout(Box<TextLayout>),
}

pub(crate) enum ConstructionTaskResultData {
    InlineLayout(Box<TextLayout>),
}

/// Accumulator threaded through layout-child collection.
///
/// `children` is the list of layout children being built up, and
/// `anonymous_block_id` is the currently-open anonymous block container (if
/// any) that wrapping children are being appended to.
#[derive(Default)]
pub(crate) struct LayoutChildren {
    pub(crate) children: ThinVec<NodeId>,
    pub(crate) anonymous_block_id: Option<NodeId>,
    /// All anonymous blocks created while collecting these layout children.
    ///
    /// These are recorded on the container node so they can be deallocated the
    /// next time it is reconstructed.
    pub(crate) anonymous_blocks: ThinVec<NodeId>,
}

impl LayoutChildren {
    /// Append a single layout child.
    fn push(&mut self, child_id: NodeId, doc: &mut BaseDocument) {
        self.maybe_push_anon_block(doc);
        self.children.push(child_id);
    }

    /// Append all layout children in `slice`.
    fn extend(&mut self, slice: &[NodeId], doc: &mut BaseDocument) {
        self.maybe_push_anon_block(doc);
        self.children.extend_from_slice(slice);
    }

    fn maybe_push_anon_block(&mut self, doc: &mut BaseDocument) {
        fn block_is_only_whitespace(doc: &BaseDocument, node_id: NodeId) -> bool {
            for child_id in doc.nodes[node_id].children.iter().copied() {
                let child = &doc.nodes[child_id];
                if !child.is_whitespace_node() {
                    return false;
                }
            }

            true
        }

        // If anonymous block node only contains whitespace then delete it
        if let Some(anon_id) = self.anonymous_block_id {
            if block_is_only_whitespace(doc, anon_id) {
                // Remove by identity, not pop(): hoisted display:contents
                // children may have been pushed after the anon block.
                if let Some(pos) = self.children.iter().rposition(|id| *id == anon_id) {
                    self.children.remove(pos);
                }
                self.anonymous_blocks.retain(|id| *id != anon_id);
                doc.remove_node_from_tree(anon_id);
            }
        }

        self.anonymous_block_id = None;
    }

    fn push_wrapped(
        &mut self,
        container_node_id: NodeId,
        child_id: NodeId,
        doc: &mut BaseDocument,
    ) {
        if self.anonymous_block_id.is_none() {
            self.create_anonymous_block(container_node_id, doc);
        }
        doc.nodes[self.anonymous_block_id.unwrap()]
            .children
            .push(child_id);
    }

    fn create_anonymous_block(&mut self, container_node_id: NodeId, doc: &mut BaseDocument) {
        use style::selector_parser::PseudoElement;

        const NAME: QualName = QualName {
            prefix: None,
            ns: ns!(html),
            local: local_name!("div"),
        };
        let node_id = doc.create_node(NodeData::AnonymousBlock(Box::new(ElementData::new(
            NAME,
            Vec::new(),
        ))));

        // Set style data
        let parent_style = doc.nodes[container_node_id].primary_styles().unwrap();
        let read_guard = doc.guard.read();
        let guards = StylesheetGuards::same(&read_guard);
        let style = doc.stylist.style_for_anonymous::<&Node>(
            &guards,
            &PseudoElement::ServoAnonymousBox,
            &parent_style,
        );
        let mut stylo_element_data = StyloElementData {
            damage: ALL_DAMAGE,
            ..Default::default()
        };
        drop(parent_style);

        stylo_element_data.styles.primary = Some(style);
        stylo_element_data.set_restyled();

        *doc.nodes[node_id]
            .stylo_element_data_mut()
            .ensure_init_mut() = stylo_element_data;

        if doc.nodes[container_node_id]
            .flags
            .contains(NodeFlags::IS_IN_DOCUMENT)
        {
            doc.nodes[node_id].flags.insert(NodeFlags::IS_IN_DOCUMENT);
        }
        doc.nodes[node_id].parent = Some(container_node_id);
        doc.nodes[node_id]
            .layout_parent
            .set(Some(container_node_id));

        self.children.push(node_id);
        self.anonymous_block_id = Some(node_id);
        self.anonymous_blocks.push(node_id);
    }
}

#[cfg(feature = "svg")]
#[cfg_attr(not(feature = "shadow-dom"), allow(unused_variables))]
fn find_inline_svg_reference(
    doc: &BaseDocument,
    svg_node_id: NodeId,
    fragment: &str,
) -> Option<NodeId> {
    #[cfg(feature = "shadow-dom")]
    if let Some(root_id) = doc.containing_shadow_root(svg_node_id) {
        // The document ID index deliberately excludes shadow descendants.
        // Resolve within this root's DOM tree, without entering nested roots
        // or falling back to an identically named document-level definition.
        let mut stack: Vec<_> = doc.nodes[root_id].children.iter().rev().copied().collect();
        while let Some(node_id) = stack.pop() {
            let node = &doc.nodes[node_id];
            if node.attr(local_name!("id")) == Some(fragment) {
                return Some(node_id);
            }
            stack.extend(node.children.iter().rev().copied());
        }
        return None;
    }

    doc.get_element_by_id(fragment)
}

#[cfg(feature = "svg")]
fn enqueue_local_svg_references(
    doc: &BaseDocument,
    root_node_id: NodeId,
    pending: &mut VecDeque<String>,
) {
    let mut stack = vec![root_node_id];
    while let Some(node_id) = stack.pop() {
        let node = &doc.nodes[node_id];
        if let Some(element) = node.data.downcast_element()
            && element.name.ns == ns!(svg)
            && element.name.local == local_name!("use")
            && let Some(fragment) = element
                .attr(local_name!("href"))
                .or_else(|| {
                    element
                        .attrs()
                        .iter()
                        .find(|attr| {
                            attr.name.ns == ns!(xlink) && attr.name.local == local_name!("href")
                        })
                        .map(|attr| attr.value.as_ref())
                })
                .and_then(|href| href.strip_prefix('#'))
            && !fragment.is_empty()
        {
            pending.push_back(fragment.to_owned());
        }
        stack.extend(node.children.iter().rev().copied());
    }
}

#[cfg(feature = "svg")]
fn is_in_subtree(doc: &BaseDocument, node_id: NodeId, root_node_id: NodeId) -> bool {
    let mut current = Some(node_id);
    while let Some(id) = current {
        if id == root_node_id {
            return true;
        }
        current = doc.nodes[id].parent;
    }
    false
}

/// Serialize an inline SVG together with definitions referenced elsewhere in
/// the same document.
///
/// Blitz paints inline SVGs as replaced images. Passing only the visible SVG's
/// subtree to usvg loses references into a sibling icon sprite, such as
/// `<use href="#icon">`. Importing those nodes into a generated `<defs>` makes
/// the source self-contained while leaving the live DOM untouched.
#[cfg(feature = "svg")]
fn serialize_inline_svg(
    doc: &BaseDocument,
    svg_node_id: NodeId,
) -> (String, std::collections::HashMap<NodeId, String>) {
    // `outer_html` lowercases attribute names, which is right for HTML and
    // wrong here: SVG attributes are case sensitive, so `viewBox` serialised as
    // `viewbox` is ignored and usvg falls back to the bounding box of the path
    // geometry. The intrinsic aspect ratio is then wrong, and `width: auto`
    // resolves against it.
    let svg_ids = super::svg_geometry::serialization_ids(doc, svg_node_id);
    let mut outer_html = String::new();
    doc.nodes[svg_node_id].write_outer_html_with_svg_ids(&mut outer_html, &svg_ids);
    outer_html = crate::util::restore_svg_attribute_case(&outer_html);
    // Checked within the root's open tag rather than across the whole string:
    // a descendant carrying an xmlns would otherwise suppress the one usvg
    // needs on the root, and usvg refuses to parse without it.
    if let Some(root_open_end) = outer_html.find('>')
        && !outer_html[..root_open_end].contains(" xmlns=\"")
    {
        outer_html.insert_str("<svg".len(), " xmlns=\"http://www.w3.org/2000/svg\"");
    }

    let current_color = doc.nodes[svg_node_id]
        .primary_styles()
        .map(|style| crate::util::absolute_color_to_svg_css(&style.clone_color()))
        .unwrap_or_else(|| "black".to_owned());

    // usvg only sees the markup, so fill and stroke that the root inherits from
    // CSS (an icon host's `fill: currentColor`, say) would be lost and paint
    // black. Write the root's computed values as presentation attributes so
    // its descendants inherit them; the root's own attributes still win.
    if let Some(style) = doc.nodes[svg_node_id].primary_styles()
        && let Some(root_open_end) = outer_html.find('>')
    {
        let color = style.clone_color();
        let paint = |paint: &style::values::computed::SVGPaint| match &paint.kind {
            style::values::generics::svg::SVGPaintKind::None => Some("none".to_owned()),
            style::values::generics::svg::SVGPaintKind::Color(value) => Some(
                crate::util::absolute_color_to_svg_css(&value.resolve_to_absolute(&color)),
            ),
            _ => None,
        };
        let svg = style.get_inherited_svg();
        let mut inherited = String::new();
        for (name, value) in [("fill", paint(&svg.fill)), ("stroke", paint(&svg.stroke))] {
            if let Some(value) = value
                && !outer_html[..root_open_end].contains(&format!(" {name}=\""))
            {
                inherited.push_str(&format!(" {name}=\"{value}\""));
            }
        }
        outer_html.insert_str("<svg".len(), &inherited);
    }
    let mut pending = VecDeque::new();
    let mut imported = HashSet::new();
    let mut definitions = String::new();

    enqueue_local_svg_references(doc, svg_node_id, &mut pending);
    while let Some(fragment) = pending.pop_front() {
        if !imported.insert(fragment.clone()) {
            continue;
        }
        let Some(reference_node_id) = find_inline_svg_reference(doc, svg_node_id, &fragment) else {
            continue;
        };
        // Already inside the SVG being serialised, so usvg can resolve it and
        // importing it again would duplicate the id.
        if is_in_subtree(doc, reference_node_id, svg_node_id) {
            continue;
        }

        enqueue_local_svg_references(doc, reference_node_id, &mut pending);
        doc.nodes[reference_node_id]
            .write_outer_html_with_current_color(&mut definitions, &current_color);
    }

    if !definitions.is_empty()
        && let Some(root_open_end) = outer_html.find('>')
    {
        let defs = format!("<defs>{definitions}</defs>");
        outer_html.insert_str(root_open_end + 1, &defs);
    }

    // An imported definition can introduce xlink attributes even when the
    // visible SVG did not contain any. Bind the prefix after importing it.
    if let Some(root_open_end) = outer_html.find('>')
        && outer_html.contains(" xlink:")
        && !outer_html[..root_open_end].contains(" xmlns:xlink=\"")
    {
        outer_html.insert_str(
            "<svg".len(),
            " xmlns:xlink=\"http://www.w3.org/1999/xlink\"",
        );
    }

    (outer_html, svg_ids)
}

#[cfg(feature = "svg")]
impl BaseDocument {
    /// Return the self-contained SVG source used by the image parser.
    ///
    /// This is intended for opt-in renderer diagnostics. Unlike `outer_html`,
    /// it includes any same-document symbols referenced by `<use>` elements.
    #[doc(hidden)]
    pub fn debug_inline_svg_source(&self, svg_node_id: NodeId) -> Option<String> {
        let node = self.get_node(svg_node_id)?;
        let element = node.element_data()?;
        (element.name.local == local_name!("svg"))
            .then(|| serialize_inline_svg(self, svg_node_id).0)
    }
}

fn push_children_and_pseudos(layout_children: &mut ThinVec<NodeId>, node: &Node) {
    if let Some(before) = node.before() {
        layout_children.push(before);
    }
    layout_children.extend(
        node.layout_dom_children()
            .iter()
            .copied()
            .filter(|child_id| {
                let child_node = node.with(*child_id);
                child_node.data.kind() != NodeKind::Comment
            }),
    );
    if let Some(after) = node.after() {
        layout_children.push(after);
    }
}

/// Push the container's children (and ::before/::after pseudos) as layout
/// children, hoisting transparently through display:contents nodes and
/// filtering out comments and whitespace.
fn push_hoisted_children_and_pseudos(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
) {
    if let Some(before) = doc.nodes[container_node_id].before() {
        out.push(before, doc);
    }
    // Iterate the flattened-tree children (cloned to avoid borrow conflicts).
    let children = doc.nodes[container_node_id].layout_dom_children().to_vec();
    for child_id in children.iter().copied() {
        let child = &doc.nodes[child_id];
        if child.data.kind() == NodeKind::Comment || child.is_whitespace_node() {
            continue;
        }
        let child_display = child.display_style().unwrap_or(Display::inline());
        if matches!(child_display.inside(), DisplayInside::Contents) {
            collect_layout_children(doc, child_id, out);
        } else {
            out.push(child_id, doc);
        }
    }
    if let Some(after) = doc.nodes[container_node_id].after() {
        out.push(after, doc);
    }
}

fn push_non_whitespace_children_and_pseudos(layout_children: &mut ThinVec<NodeId>, node: &Node) {
    if let Some(before) = node.before() {
        layout_children.push(before);
    }
    layout_children.extend(
        node.layout_dom_children()
            .iter()
            .copied()
            .filter(|child_id| {
                let child_node = node.with(*child_id);
                !child_node.is_whitespace_node() && child_node.data.kind() != NodeKind::Comment
            }),
    );
    if let Some(after) = node.after() {
        layout_children.push(after);
    }
}

/// Convert a relative line height to an absolute one
fn resolve_line_height(line_height: parley::LineHeight, font_size: f32) -> f32 {
    match line_height {
        parley::LineHeight::FontSizeRelative(relative) => relative * font_size,
        parley::LineHeight::Absolute(absolute) => absolute,
        parley::LineHeight::MetricsRelative(relative) => relative * font_size, //unreachable!(),
    }
}

/// Result of classifying the in-flow children of a flow container as
/// all-block, all-inline and/or all-out-of-flow.
struct FlowClassification {
    all_block: bool,
    all_inline: bool,
    all_out_of_flow: bool,
    has_contents: bool,
}

impl Default for FlowClassification {
    fn default() -> Self {
        Self {
            all_block: true,
            all_inline: true,
            all_out_of_flow: true,
            has_contents: false,
        }
    }
}

/// Classify `children` for inline-vs-block layout, recursing transparently
/// through display:contents nodes (whose children participate in the
/// container's formatting context).
fn classify_flow_children(
    doc: &BaseDocument,
    children: &[NodeId],
    classification: &mut FlowClassification,
) {
    let Some(_depth_guard) = super::LayoutDepthGuard::enter() else {
        return;
    };

    for child_id in children.iter().copied() {
        let child = &doc.nodes[child_id];

        // Comment nodes generate no boxes and must not affect the
        // inline-vs-block classification: an unstyled comment would
        // default to display:inline below and force an inline
        // formatting context on the container, swallowing element
        // siblings into the inline layout (zero-sizing any
        // out-of-flow ones).
        if child.data.kind() == NodeKind::Comment {
            continue;
        }

        // Unwraps on Text and SVG nodes
        let style = child.primary_styles();
        let style = style.as_ref();
        let display = style
            .map(|s| s.clone_display())
            .unwrap_or(Display::inline());
        if matches!(display.inside(), DisplayInside::Contents) {
            // Transparent for box generation: the contents node casts
            // no vote itself; its children decide.
            classification.has_contents = true;
            classify_flow_children(doc, child.layout_dom_children(), classification);
        } else if matches!(display.inside(), DisplayInside::None) {
            // display:none children generate no boxes and cast no vote.
            continue;
        } else {
            let position = style
                .map(|s| s.clone_position())
                .unwrap_or(PositionProperty::Static);
            let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);

            // Ignore nodes that are entirely whitespace
            if child.is_whitespace_node() {
                continue;
            }

            let is_in_flow = matches!(
                position,
                PositionProperty::Static | PositionProperty::Relative | PositionProperty::Sticky
            ) && matches!(float, Float::None);

            if !is_in_flow {
                continue;
            }

            classification.all_out_of_flow = false;
            match display.outside() {
                DisplayOutside::None => {}
                DisplayOutside::Block
                | DisplayOutside::TableCaption
                | DisplayOutside::InternalTable => classification.all_inline = false,
                DisplayOutside::Inline => {
                    classification.all_block = false;

                    // We need the "complex" tree fixing when an inline contains a block
                    if child.is_or_contains_block() {
                        classification.all_inline = false;
                    }
                }
            }
        }
    }
}

pub(crate) fn collect_layout_children(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
) {
    // Reset construction flags
    // TODO: make incremental and only remove this if the element is no longer an inline root
    doc.nodes[container_node_id]
        .flags
        .reset_construction_flags();
    if let Some(element_data) = doc.nodes[container_node_id].element_data_mut() {
        element_data.take_inline_layout();
    }

    flush_pseudo_elements(doc, container_node_id);

    if let Some(el) = doc.nodes[container_node_id].data.downcast_element() {
        // Handle text inputs
        let tag_name = el.name.local.as_ref();
        if matches!(tag_name, "input" | "textarea") {
            let type_attr: Option<&str> = doc.nodes[container_node_id]
                .data
                .downcast_element()
                .and_then(|el| el.attr(local_name!("type")));
            if tag_name == "textarea" {
                create_text_editor(doc, container_node_id, true);
                return;
            } else if matches!(
                type_attr,
                None | Some("text" | "password" | "email" | "number" | "search" | "tel" | "url")
            ) {
                create_text_editor(doc, container_node_id, false);
                return;
            } else if matches!(type_attr, Some("checkbox" | "radio")) {
                create_checkbox_input(doc, container_node_id);
                return;
            }
        }

        // A select has no in-flow content of its own: `option { display: none }`
        // in the user-agent sheet sees to that, so returning here costs nothing
        // and keeps the options out of the box the control occupies.
        if tag_name == "select" {
            create_select(doc, container_node_id);
            return;
        }

        #[cfg(feature = "svg")]
        if matches!(tag_name, "svg") {
            // Serialised rather than `outer_html`, so that symbols referenced
            // through `<use href="#id">` from elsewhere in the document travel
            // with it. usvg only sees this string, so a reference it cannot
            // resolve is simply not drawn.
            let (outer_html, svg_ids) = serialize_inline_svg(doc, container_node_id);

            match crate::util::parse_svg_image(outer_html.as_bytes()) {
                Ok(svg) => {
                    let geometry = Arc::new(super::svg_geometry::SvgGeometry::build(
                        doc,
                        container_node_id,
                        &svg.tree,
                        &svg_ids,
                    ));
                    let element = doc
                        .get_node_mut(container_node_id)
                        .unwrap()
                        .element_data_mut()
                        .unwrap();
                    element.svg_geometry = Some(geometry);
                    element.special_data =
                        SpecialElementData::Image(Box::new(crate::node::ImageData::Svg(svg)));
                }
                Err(err) => {
                    let element = doc
                        .get_node_mut(container_node_id)
                        .unwrap()
                        .element_data_mut()
                        .unwrap();
                    element.svg_geometry = None;
                    element.special_data = SpecialElementData::None;
                    #[cfg(feature = "tracing")]
                    tracing::warn!(
                        node_id = ?container_node_id,
                        html = outer_html,
                        error = ?err,
                        "SVG parse failed",
                    );
                    #[cfg(not(feature = "tracing"))]
                    let _ = err;
                }
            };

            // Descendants are consumed by the image parser, rather than by
            // taffy. Retain their style source and clear consumed damage so
            // later style changes rebuild this cache once.
            doc.iter_subtree_mut(container_node_id, |id: NodeId, doc: &mut BaseDocument| {
                let style = doc.nodes[id].primary_styles().map(|style| (*style).clone());
                if let Some(element) = doc.nodes[id].element_data_mut() {
                    element.style_source = style;
                }
                doc.nodes[id].remove_damage(ALL_DAMAGE);
            });
            return;
        }

        //Only ol tags have start and reversed attributes
        let (mut index, reversed) = if tag_name == "ol" {
            (
                el.attr_parsed(local_name!("start"))
                    .map(|start: usize| start - 1)
                    .unwrap_or(0),
                el.attr_parsed(local_name!("reversed")).unwrap_or(false),
            )
        } else {
            (1, false)
        };
        collect_list_item_children(doc, &mut index, reversed, container_node_id);
    }

    // Skip further construction if the node has no children or psuedo-children
    {
        let node = &doc.nodes[container_node_id];
        if node.layout_dom_children().is_empty()
            && node.before().is_none()
            && node.after().is_none()
        {
            return;
        }
    }

    let container_display = doc.nodes[container_node_id].display_style().unwrap_or(
        match doc.nodes[container_node_id].data.kind() {
            NodeKind::AnonymousBlock => Display::Block,
            _ => Display::Inline,
        },
    );

    match container_display.inside() {
        DisplayInside::None => {}
        DisplayInside::Contents => {
            doc.nodes[container_node_id]
                .remove_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
            // display:contents is transparent for box generation: hoist the
            // children THEMSELVES (not their layout children) into the
            // parent, recursing only through nested contents nodes.
            push_hoisted_children_and_pseudos(doc, container_node_id, out);
        }
        DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell => {
            // An anonymous table box, fused into this container rather than
            // inserted under it.
            //
            // `table { display: block }` is the standard wide-table
            // horizontal-scroll pattern, and it left `thead` and `tbody` as
            // plain block children whose own displays have no mapping in the
            // style conversion. They fell through to Taffy's default, which is
            // flex, so every row rendered SIDE BY SIDE. CSS 2.1 17.2.1 requires
            // an anonymous table box around misparented table-internal boxes.
            //
            // Fusing is exact when the container holds nothing but those boxes,
            // which is this whole pattern and every case seen on a real page:
            // the anonymous table would be the container's only child and would
            // take its content box. A container with mixed content still needs a
            // separate anonymous box, and does not get one here.
            if block_contains_only_table_internals(doc, container_node_id) {
                return make_table_root(doc, container_node_id, out);
            }

            // display:contents children are transparent for box generation:
            // their children participate in this container's formatting
            // context, so classification must recurse into them.
            let mut classification = FlowClassification::default();
            classify_flow_children(
                doc,
                doc.nodes[container_node_id].layout_dom_children(),
                &mut classification,
            );

            if classification.all_out_of_flow {
                // Contents-transparent: a display:contents child may be
                // holding the out-of-flow elements (otherwise the contents
                // node itself would be pushed as a layout box).
                return push_hoisted_children_and_pseudos(doc, container_node_id, out);
            }

            // TODO: fix display:contents
            if classification.all_inline {
                let existing_layout = doc.nodes[container_node_id]
                    .element_data_mut()
                    .and_then(|el| el.inline_layout_data.take());
                let layout = existing_layout.unwrap_or_else(|| Box::new(TextLayout::new()));

                // Queue node for inline layout construction. Deferring construction of inline layouts to a
                // dedicated phase allows us to multithread the expensive text shaping step.
                doc.deferred_construction_nodes.push(ConstructionTask {
                    node_id: container_node_id,
                    data: ConstructionTaskData::InlineLayout(layout),
                });
                doc.nodes[container_node_id]
                    .flags
                    .insert(NodeFlags::IS_INLINE_ROOT);

                find_inline_layout_embedded_boxes(doc, container_node_id, &mut out.children);
                return;
            }

            // If the children are either all inline or all block then simply return the regular children
            // as the layout children
            if classification.all_block & !classification.has_contents {
                return push_non_whitespace_children_and_pseudos(
                    &mut out.children,
                    &doc.nodes[container_node_id],
                );
            } else if classification.all_inline & !classification.has_contents {
                return push_children_and_pseudos(&mut out.children, &doc.nodes[container_node_id]);
            }

            fn block_item_needs_wrap(
                child_node_kind: NodeKind,
                display_outside: DisplayOutside,
            ) -> bool {
                child_node_kind == NodeKind::Text || display_outside == DisplayOutside::Inline
            }
            collect_complex_layout_children(
                doc,
                container_node_id,
                out,
                false,
                &block_item_needs_wrap,
            );
        }
        DisplayInside::Flex | DisplayInside::Grid => {
            let has_text_node_or_contents = doc.nodes[container_node_id]
                .layout_dom_children()
                .iter()
                .copied()
                .map(|child_id| &doc.nodes[child_id])
                .any(|child| {
                    let display = child.display_style().unwrap_or(Display::inline());
                    let node_kind = child.data.kind();
                    display.inside() == DisplayInside::Contents || node_kind == NodeKind::Text
                });

            if !has_text_node_or_contents {
                return push_non_whitespace_children_and_pseudos(
                    &mut out.children,
                    &doc.nodes[container_node_id],
                );
            }

            fn flex_or_grid_item_needs_wrap(
                child_node_kind: NodeKind,
                _display_outside: DisplayOutside,
            ) -> bool {
                child_node_kind == NodeKind::Text
            }
            collect_complex_layout_children(
                doc,
                container_node_id,
                out,
                true,
                &flex_or_grid_item_needs_wrap,
            );
        }

        DisplayInside::Table => make_table_root(doc, container_node_id, out),

        _ => {
            // Internal table boxes can receive direct text from malformed or
            // authored display combinations. Passing that raw text to Taffy
            // is invalid: text carries neither a style nor a layout cache.
            // This check is restricted to the specialised-display fallback
            // and runs only while rebuilding its box tree, never on an idle
            // layout frame.
            let has_direct_text = doc.nodes[container_node_id]
                .layout_dom_children()
                .iter()
                .copied()
                .any(|child_id| {
                    let child = &doc.nodes[child_id];
                    child.data.kind() == NodeKind::Text && !child.is_whitespace_node()
                });
            if has_direct_text {
                let existing_layout = doc.nodes[container_node_id]
                    .element_data_mut()
                    .and_then(|el| el.inline_layout_data.take());
                let layout = existing_layout.unwrap_or_else(|| Box::new(TextLayout::new()));
                doc.deferred_construction_nodes.push(ConstructionTask {
                    node_id: container_node_id,
                    data: ConstructionTaskData::InlineLayout(layout),
                });
                doc.nodes[container_node_id]
                    .flags
                    .insert(NodeFlags::IS_INLINE_ROOT);
                find_inline_layout_embedded_boxes(doc, container_node_id, &mut out.children);
                return;
            }
            push_non_whitespace_children_and_pseudos(
                &mut out.children,
                &doc.nodes[container_node_id],
            );
        }
    }
}

/// Turn `container_node_id` into a table root and give it the flattened grid of
/// cells as its layout children.
fn make_table_root(doc: &mut BaseDocument, container_node_id: NodeId, out: &mut LayoutChildren) {
    let (table_context, tlayout_children) = build_table_context(doc, container_node_id);
    #[allow(clippy::arc_with_non_send_sync)]
    let data = SpecialElementData::TableRoot(Arc::new(table_context));
    doc.nodes[container_node_id]
        .flags
        .insert(NodeFlags::IS_TABLE_ROOT);
    doc.nodes[container_node_id]
        .data
        .downcast_element_mut()
        .unwrap()
        .special_data = data;
    if let Some(before) = doc.nodes[container_node_id].before() {
        out.push(before, doc);
    }
    out.extend(&tlayout_children, doc);
    if let Some(after) = doc.nodes[container_node_id].after() {
        out.push(after, doc);
    }
}

/// Whether every box this container generates is a table-internal one, so the
/// container is the table its author took the `display: table` off.
fn block_contains_only_table_internals(doc: &BaseDocument, container_node_id: NodeId) -> bool {
    // Not for an anonymous block: those are generated *by* this pass, and one
    // of them wrapping table internals means the wrapping has already been
    // decided elsewhere.
    if doc.nodes[container_node_id]
        .data
        .downcast_element()
        .is_none()
    {
        return false;
    }

    let mut saw_table_internal = false;
    for child_id in doc.nodes[container_node_id]
        .layout_dom_children()
        .iter()
        .copied()
    {
        let child = &doc.nodes[child_id];
        if child.data.kind() == NodeKind::Comment || child.is_whitespace_node() {
            continue;
        }
        let Some(display) = child.display_style() else {
            // A text child: real content, so this is a block with a stray table
            // box in it and not a table.
            return false;
        };
        match display.inside() {
            DisplayInside::None => {}
            DisplayInside::TableRowGroup
            | DisplayInside::TableHeaderGroup
            | DisplayInside::TableFooterGroup
            | DisplayInside::TableRow
            | DisplayInside::TableCell
            | DisplayInside::TableColumn
            | DisplayInside::TableColumnGroup => saw_table_internal = true,
            _ => return false,
        }
    }

    saw_table_internal
}

/// Extract the text generated by a pseudo-element's `content` property
/// (only string content items are currently supported).
fn pe_content_text(style: &style::properties::ComputedValues) -> Option<&str> {
    match &style.get_counters().content {
        Content::Items(item_data) => {
            let items = &item_data.items[0..item_data.alt_start];
            match items.first() {
                Some(ContentItem::String(owned_str)) => Some(owned_str),
                _ => {
                    // TODO: other types of content
                    None
                }
            }
        }
        _ => None,
    }
}

fn flush_pseudo_elements(doc: &mut BaseDocument, node_id: NodeId) {
    let (before_style, after_style, before_node_id, after_node_id) = {
        let node = &doc.nodes[node_id];

        let before_node_id = node.before();
        let after_node_id = node.after();

        // Note: yes these are kinda backwards
        let style_data = node.stylo_element_data_opt().and_then(|s| s.get());
        let before_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[1].clone());
        let after_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[0].clone());

        (before_style, after_style, before_node_id, after_node_id)
    };

    // Sync pseudo element
    // TODO: Make incremental
    for (idx, pe_style, pe_node_id) in [
        (1, before_style, before_node_id),
        (0, after_style, after_node_id),
    ] {
        // Delete psuedo element if it exists but shouldn't
        if let (Some(pe_node_id), None) = (pe_node_id, &pe_style) {
            doc.remove_and_drop_pe(pe_node_id);
            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, None);
            node.insert_damage(ALL_DAMAGE);
        }

        // Create pseudo element if it should exist but doesn't
        if let (None, Some(pe_style)) = (pe_node_id, &pe_style) {
            let new_node_id = doc.create_node(NodeData::AnonymousBlock(Box::new(
                ElementData::new(DUMMY_NAME, Vec::new()),
            )));
            doc.nodes[new_node_id].parent = Some(node_id);
            doc.nodes[new_node_id].layout_parent.set(Some(node_id));
            if doc.nodes[node_id].flags.contains(NodeFlags::IS_IN_DOCUMENT) {
                doc.nodes[new_node_id]
                    .flags
                    .insert(NodeFlags::IS_IN_DOCUMENT);
            }

            if let Some(text) = pe_content_text(pe_style) {
                let text = text.to_string();
                let text_node_id = doc.create_text_node(&text);
                doc.nodes[text_node_id].parent = Some(new_node_id);
                doc.nodes[new_node_id].children.push(text_node_id);
            }

            let mut element_data = StyloElementData::default();
            element_data.styles.primary = Some(pe_style.clone());
            element_data.set_restyled();
            element_data.damage = ALL_DAMAGE;
            *doc.nodes[new_node_id]
                .stylo_element_data_mut()
                .ensure_init_mut() = element_data;

            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, Some(new_node_id));
            node.insert_damage(ALL_DAMAGE);
        }

        // Else: Update psuedo element
        if let (Some(pe_node_id), Some(pe_style)) = (pe_node_id, pe_style) {
            // Sync the pseudo-element's text node with its `content` style, which
            // may have changed (e.g. `details[open] summary::after { content: ... }`).
            //
            // Note: this deliberately compares the text itself rather than relying on
            // the style-pointer comparison below, as the pseudo-element's style may
            // already have been updated by `sync_pseudo_element_styles` during damage
            // propagation without the text having been updated.
            let new_text = pe_content_text(&pe_style).map(str::to_string);
            let existing_text_node_id = doc.nodes[pe_node_id]
                .children
                .first()
                .copied()
                .filter(|&child_id| doc.nodes[child_id].is_text_node());
            match (existing_text_node_id, new_text) {
                (Some(text_node_id), Some(new_text)) => {
                    let text_data = doc.nodes[text_node_id].text_data_mut().unwrap();
                    if text_data.content != new_text {
                        text_data.content = new_text;
                        doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                    }
                }
                (None, Some(new_text)) => {
                    let text_node_id = doc.create_text_node(&new_text);
                    doc.nodes[text_node_id].parent = Some(pe_node_id);
                    doc.nodes[pe_node_id].children.push(text_node_id);
                    doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                }
                (Some(text_node_id), None) => {
                    doc.nodes[pe_node_id]
                        .children
                        .retain(|&child_id| child_id != text_node_id);
                    doc.remove_node_from_tree(text_node_id);
                    doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                }
                (None, None) => {}
            }

            let mut node_styles = doc.nodes[pe_node_id]
                .stylo_element_data_opt_mut()
                .and_then(|s| s.get_mut());
            let node_styles = &mut node_styles.as_mut().unwrap();
            node_styles.damage.insert(ALL_DAMAGE);
            let primary_styles = &mut node_styles.styles.primary;

            if !std::ptr::eq(&**primary_styles.as_ref().unwrap(), &*pe_style) {
                *primary_styles = Some(pe_style);
                node_styles.set_restyled();
            }
        }
    }
}

/// Handles the cases where there are text nodes or inline nodes that need to be wrapped in an anonymous block node
fn collect_complex_layout_children(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
    hide_whitespace: bool,
    needs_wrap: &dyn Fn(NodeKind, DisplayOutside) -> bool,
) {
    collect_complex_layout_children_inner(doc, container_node_id, out, hide_whitespace, needs_wrap);

    // If anonymous block node only contains whitespace then delete it, else push it
    out.maybe_push_anon_block(doc);
}

/// The classification loop, without closing the open anonymous block.
///
/// Split out so a `display: contents` child can be recursed into without
/// ending the anonymous box being filled. Text either side of such a child
/// belongs in one anonymous item, and closing it here would split it in two.
fn collect_complex_layout_children_inner(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
    hide_whitespace: bool,
    needs_wrap: &dyn Fn(NodeKind, DisplayOutside) -> bool,
) {
    let Some(_depth_guard) = super::LayoutDepthGuard::enter() else {
        return;
    };

    doc.iter_layout_children_and_pseudos_mut(container_node_id, |child_id, doc| {
        // Get node kind (text, element, comment, etc)
        let child_node_kind = doc.nodes[child_id].data.kind();

        // Get Display style. Default to inline because nodes without styles are probably text nodes
        let contains_block = doc.nodes[child_id].is_or_contains_block();
        let child_display = &doc.nodes[child_id]
            .display_style()
            .unwrap_or(Display::inline());
        let display_inside = child_display.inside();
        let display_outside = if contains_block {
            DisplayOutside::Block
        } else {
            child_display.outside()
        };

        let is_whitespace_node = doc.nodes[child_id].is_whitespace_node();

        // Skip comment nodes. Note that we do *not* skip `Display::None` nodes as they may need to be hidden.
        // Taffy knows how to deal with `Display::None` children.
        //
        // Also hide all-whitespace flexbox children as these should be ignored
        if child_node_kind == NodeKind::Comment || (hide_whitespace && is_whitespace_node) {
            // return;
        }
        // Recurse into `Display::Contents` nodes.
        //
        // Through this same loop, not through `collect_layout_children`. A
        // `display: contents` element generates no box and its children join
        // *this* container's formatting context, so this container's wrapping
        // rule is the one that applies to them. Hoisting them by the general
        // path skipped that rule, and a flex container whose contents child
        // held raw text got the text as a direct flex item. Text carries no
        // style, so taffy asking that item for one panicked with "`style` is
        // not available on this node kind". Four lines of HTML reproduce it:
        //
        // ```html
        // <div style="display:flex"><span style="display:contents">t</span></div>
        // ```
        //
        // The preparation `collect_layout_children` would have done for the
        // hoisted node is repeated here, because its children are read below
        // and its pseudo-elements have to exist before they can be.
        else if display_inside == DisplayInside::Contents {
            doc.nodes[child_id].flags.reset_construction_flags();
            if let Some(element_data) = doc.nodes[child_id].element_data_mut() {
                element_data.take_inline_layout();
            }
            flush_pseudo_elements(doc, child_id);
            collect_complex_layout_children_inner(doc, child_id, out, hide_whitespace, needs_wrap);
        }
        // Push nodes that need wrapping into the current "anonymous block container".
        // If there is not an open one then we create one.
        else if needs_wrap(child_node_kind, display_outside) {
            out.push_wrapped(container_node_id, child_id, doc);
        }
        // Else push the child directly (and close any open "anonymous block container")
        else {
            out.push(child_id, doc);
        }
    });
}

fn create_text_editor(doc: &mut BaseDocument, input_element_id: NodeId, is_multiline: bool) {
    let needs_init = doc.nodes[input_element_id]
        .element_data()
        .is_some_and(|el| !matches!(el.special_data, SpecialElementData::TextInput(_)));
    let initial_textarea_text = if needs_init && is_multiline {
        Some(doc.nodes[input_element_id].text_content())
    } else {
        None
    };

    let node = &mut doc.nodes[input_element_id];
    let parley_style = node
        .primary_styles()
        .as_ref()
        .map(|s| stylo_to_parley::style(node.id, s))
        .unwrap_or_default();

    let element = &mut node.data.downcast_element_mut().unwrap();
    let placeholder = element.attr(local_name!("placeholder")).map(str::to_owned);
    if !matches!(element.special_data, SpecialElementData::TextInput(_)) {
        let mut text_input_data = TextInputData::new(is_multiline);
        let editor = &mut text_input_data.editor;
        if let Some(text) = initial_textarea_text.as_deref() {
            editor.set_text(text);
        } else {
            editor.set_text(element.attr(local_name!("value")).unwrap_or(""));
        }
        element.special_data = SpecialElementData::TextInput(text_input_data);
    }

    let SpecialElementData::TextInput(text_input_data) = &mut element.special_data else {
        unreachable!();
    };

    // Clearing the wrap width here means the next measure has to set it again,
    // so the remembered width has to be cleared with it. Leaving it behind made
    // `sync_multiline_width` believe the editor was already laid out for that
    // width and skip the call, and the editor stayed unwrapped for the rest of
    // its life: a long line ran off the side of a textarea and out of sight.
    text_input_data.layout_width = None;

    let editor = &mut text_input_data.editor;
    editor.set_scale(doc.viewport.scale_f64() as f32);
    editor.set_width(None);

    let styles = editor.edit_styles();
    styles.retain(|_| false);
    // The whole resolved text style, not just size and colour.
    //
    // The wrapping properties are the load-bearing ones: without WordBreak and
    // OverflowWrap the editor cannot break a long unbroken run of characters,
    // so `overflow-wrap: anywhere` in a stylesheet has nothing to act on and
    // the text runs off the side of the box no matter what width it is given.
    // A composer that autosizes on `scrollHeight` then never grows, because the
    // text is always exactly one line tall.
    //
    // The font properties matter for the same reason a measurement does: the
    // editor lays out with whatever it was told, so a family or weight left
    // behind here is a field that measures a different size than it paints.
    styles.insert(StyleProperty::FontFamily(parley_style.font_family));
    styles.insert(StyleProperty::FontSize(parley_style.font_size));
    styles.insert(StyleProperty::FontWidth(parley_style.font_width));
    styles.insert(StyleProperty::FontStyle(parley_style.font_style));
    styles.insert(StyleProperty::FontWeight(parley_style.font_weight));
    styles.insert(StyleProperty::FontVariations(parley_style.font_variations));
    styles.insert(StyleProperty::FontFeatures(parley_style.font_features));
    styles.insert(StyleProperty::Locale(parley_style.locale));
    styles.insert(StyleProperty::LineHeight(parley_style.line_height));
    styles.insert(StyleProperty::WordSpacing(parley_style.word_spacing));
    styles.insert(StyleProperty::LetterSpacing(parley_style.letter_spacing));
    styles.insert(StyleProperty::WordBreak(parley_style.word_break));
    styles.insert(StyleProperty::OverflowWrap(parley_style.overflow_wrap));
    styles.insert(StyleProperty::TextWrapMode(parley_style.text_wrap_mode));
    styles.insert(StyleProperty::Brush(parley_style.brush));

    editor.refresh_layout(&mut doc.font_ctx.lock().unwrap(), &mut doc.layout_ctx);

    // Cloned from the value editor so it inherits the styles just applied.
    // Kept as its own editor rather than shown by swapping the value's text,
    // which is how this was first written and why an empty field could report
    // its placeholder as its value.
    text_input_data.placeholder_editor = placeholder.filter(|text| !text.is_empty()).map(|text| {
        let mut placeholder_editor = text_input_data.editor.clone();
        placeholder_editor.set_text(&text);
        placeholder_editor.refresh_layout(&mut doc.font_ctx.lock().unwrap(), &mut doc.layout_ctx);
        placeholder_editor
    });
}

fn create_checkbox_input(doc: &mut BaseDocument, input_element_id: NodeId) {
    let node = &mut doc.nodes[input_element_id];

    let element = &mut node.data.downcast_element_mut().unwrap();
    if !matches!(element.special_data, SpecialElementData::CheckboxInput(_)) {
        let checked = element.has_attr(local_name!("checked"));
        element.special_data = SpecialElementData::CheckboxInput(checked);
    }
}

fn create_select(doc: &mut BaseDocument, select_element_id: NodeId) {
    // Read before the node is borrowed mutably: the seed comes from the
    // options, which are other nodes.
    let initial = doc.initial_select_data(select_element_id);
    let option_count = initial.len();

    let node = &mut doc.nodes[select_element_id];
    let element = &mut node.data.downcast_element_mut().unwrap();
    match element.special_data {
        // Construction runs again on every resolve. Re-seeding would put the
        // control back to its parsed state on the next frame, so a selection
        // made by the user or by script would survive exactly until anything
        // else on the page changed. Only the option count is refreshed.
        SpecialElementData::Select(ref mut data) => data.resize(option_count),
        _ => element.special_data = SpecialElementData::Select(initial),
    }
}

/// Find and return the "layout_children" (inline boxes) for an inline layout
/// without actually constructing the layout. This allows us to defer the expensive
/// construction of the Parley layout (which invokes text shaping) to a paralell phase.
pub(crate) fn find_inline_layout_embedded_boxes(
    doc: &mut BaseDocument,
    inline_context_root_node_id: NodeId,
    layout_children: &mut ThinVec<NodeId>,
) {
    flush_inline_pseudos_recursive(doc, inline_context_root_node_id);

    iter_children_and_pseudos!(doc.nodes[inline_context_root_node_id], |child_id| {
        find_inline_layout_embedded_boxes_recursive(
            &mut doc.nodes,
            inline_context_root_node_id,
            child_id,
            layout_children,
        );
    });

    fn flush_inline_pseudos_recursive(doc: &mut BaseDocument, node_id: NodeId) {
        doc.iter_layout_children_mut(node_id, |child_id, doc| {
            flush_pseudo_elements(doc, child_id);
            let display = doc.nodes[node_id]
                .display_style()
                .unwrap_or(Display::inline());
            let do_recurse = match (display.outside(), display.inside()) {
                (DisplayOutside::None, DisplayInside::Contents) => true,
                (DisplayOutside::Inline, DisplayInside::Flow) => true,
                (_, _) => false,
            };
            if do_recurse {
                flush_inline_pseudos_recursive(doc, child_id);
            }
        });
    }

    fn find_inline_layout_embedded_boxes_recursive(
        nodes: &mut crate::NodeTree,
        parent_id: NodeId,
        node_id: NodeId,
        layout_children: &mut ThinVec<NodeId>,
    ) {
        let node = &mut nodes[node_id];

        // Set layout_parent for node.
        node.layout_parent.set(Some(parent_id));

        match &node.data {
            // A fragment generates no box. It has no parent by definition, so
            // it is never reached from a document walk; the arm exists because
            // the match is exhaustive, not because it can happen.
            NodeData::DocumentFragment => {}
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = node.display_style().unwrap_or(Display::inline());

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                        iter_children!(nodes[node_id], |child_id| {
                            find_inline_layout_embedded_boxes_recursive(
                                nodes,
                                parent_id,
                                child_id,
                                layout_children,
                            );
                        });
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if is_replaced_element(tag_name)
                            || *tag_name == local_name!("input")
                            || *tag_name == local_name!("textarea")
                            || *tag_name == local_name!("button")
                        {
                            layout_children.push(node_id);
                        } else if *tag_name == local_name!("br") {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                        } else {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            iter_children_and_pseudos!(nodes[node_id], |child_id| {
                                find_inline_layout_embedded_boxes_recursive(
                                    nodes,
                                    node_id,
                                    child_id,
                                    layout_children,
                                );
                            });
                        }
                    }
                    // Inline box
                    (_, _) => {
                        layout_children.push(node_id);
                    }
                };
            }
            NodeData::Comment { .. } | NodeData::Text(_) | NodeData::ShadowRoot(_) => {
                node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}

pub(crate) fn build_inline_layout_into(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: NodeId,
) {
    // Get the inline context's root node's text styles
    let root_node = &nodes[inline_context_root_node_id];
    let root_node_style = root_node.primary_styles().or_else(|| {
        root_node
            .parent
            .and_then(|parent_id| nodes[parent_id].primary_styles())
    });

    let parley_style = root_node_style
        .as_ref()
        .map(|s| stylo_to_parley::style(inline_context_root_node_id, s))
        .unwrap_or_default();

    let root_line_height = resolve_line_height(parley_style.line_height, parley_style.font_size);

    // Create a parley tree builder
    let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &parley_style);

    // Parley's `WhiteSpaceCollapse::Collapse` trims both ends of every style span,
    // which drops spaces around inline elements (`more. <em>Google</em> has` ->
    // `more.Googlehas`) because each text node and inline element pushes its own
    // style span. Keep Parley in Preserve mode and collapse whitespace across the
    // whole inline formatting context here.
    let collapse_mode = root_node_style
        .as_ref()
        .map(|s| s.get_inherited_text().white_space_collapse)
        .map(stylo_to_parley::white_space_collapse)
        .unwrap_or(WhiteSpaceCollapse::Collapse);
    builder.set_white_space_mode(WhiteSpaceCollapse::Preserve);

    let mut ws = InlineWhitespaceState {
        at_line_start: true,
        pending_space: false,
        scratch: String::new(),
    };

    let text_transform = root_node_style
        .as_ref()
        .map(|s| s.clone_text_transform() & TextTransform::CASE_TRANSFORMS)
        .unwrap_or(TextTransform::NONE);

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        match marker {
            // Bullet glyphs live in the bundled bullet font. The position-outside
            // path already asks for it; without the same span here a marker like
            // disclosure-closed (U+25B8) falls back to the element's own font and
            // renders as a missing glyph.
            Marker::Char(char) => {
                let mut marker_style = parley_style.clone();
                marker_style.font_family = BULLET_FONT_FAMILY.into();
                builder.push_style_span(marker_style);
                builder.push_text(&char.to_string());
                builder.pop_style_span();
                ws.at_line_start = false;
                ws.pending_space = true;
            }
            Marker::String(str) => {
                ws.push_text(&mut builder, str, collapse_mode);
            }
        }
    };

    if let Some(before_id) = root_node.before() {
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            before_id,
            collapse_mode,
            text_transform,
            root_line_height,
            &mut ws,
        );
    }
    for child_id in root_node.layout_dom_children().iter().copied() {
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            child_id,
            collapse_mode,
            text_transform,
            root_line_height,
            &mut ws,
        );
    }
    if let Some(after_id) = root_node.after() {
        build_inline_layout_recursive(
            &mut builder,
            nodes,
            inline_context_root_node_id,
            after_id,
            collapse_mode,
            text_transform,
            root_line_height,
            &mut ws,
        );
    }

    text_layout.text = builder.build_into(&mut text_layout.layout);
    // These measurements belong to the previous shaped runs and scale.
    text_layout.content_widths = None;
    text_layout.laid_out_at = None;
    return;

    struct InlineWhitespaceState {
        at_line_start: bool,
        pending_space: bool,
        scratch: String,
    }

    impl InlineWhitespaceState {
        fn push_text(
            &mut self,
            builder: &mut TreeBuilder<TextBrush>,
            text: &str,
            mode: WhiteSpaceCollapse,
        ) {
            match mode {
                WhiteSpaceCollapse::Preserve => {
                    if self.pending_space {
                        builder.push_text(" ");
                        self.pending_space = false;
                    }
                    if !text.is_empty() {
                        builder.push_text(text);
                        self.at_line_start = text.ends_with('\n');
                    }
                }
                WhiteSpaceCollapse::Collapse => {
                    self.scratch.clear();
                    for c in text.chars() {
                        if c.is_ascii_whitespace() {
                            if !self.at_line_start {
                                self.pending_space = true;
                            }
                        } else {
                            if self.pending_space {
                                self.scratch.push(' ');
                                self.pending_space = false;
                            }
                            self.scratch.push(c);
                            self.at_line_start = false;
                        }
                    }
                    if !self.scratch.is_empty() {
                        builder.push_text(&self.scratch);
                    }
                }
            }
        }

        fn push_break(&mut self, builder: &mut TreeBuilder<TextBrush>) {
            self.pending_space = false;
            self.at_line_start = true;
            builder.push_text("\n");
        }

        fn before_inline_box(&mut self, builder: &mut TreeBuilder<TextBrush>, kind: InlineBoxKind) {
            if kind == InlineBoxKind::InFlow {
                if self.pending_space {
                    builder.push_text(" ");
                    self.pending_space = false;
                }
                self.at_line_start = false;
            }
        }
    }

    fn build_inline_layout_recursive(
        builder: &mut TreeBuilder<TextBrush>,
        nodes: &crate::NodeTree,
        parent_id: NodeId,
        node_id: NodeId,
        collapse_mode: WhiteSpaceCollapse,
        parent_text_transform: TextTransform,
        root_line_height: f32,
        ws: &mut InlineWhitespaceState,
    ) {
        let node = &nodes[node_id];

        // Set layout_parent for node.
        node.layout_parent.set(Some(parent_id));

        let style = node.primary_styles();
        let style = style.as_ref();

        // Set whitespace collapsing mode
        let collapse_mode = style
            .map(|s| s.clone_white_space_collapse())
            .map(stylo_to_parley::white_space_collapse)
            .unwrap_or(collapse_mode);

        let text_transform = style
            .map(|s| s.clone_text_transform() & TextTransform::CASE_TRANSFORMS)
            .unwrap_or(TextTransform::NONE);

        match &node.data {
            // A fragment generates no box. It has no parent by definition, so
            // it is never reached from a document walk; the arm exists because
            // the match is exhaustive, not because it can happen.
            NodeData::DocumentFragment => {}
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = node.display_style().unwrap_or(Display::inline());
                let position = style
                    .map(|s| s.clone_position())
                    .unwrap_or(PositionProperty::Static);
                let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);
                let box_kind = if position.is_absolutely_positioned() {
                    InlineBoxKind::OutOfFlow
                } else if float.is_floating() {
                    InlineBoxKind::CustomOutOfFlow
                } else {
                    InlineBoxKind::InFlow
                };

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        for child_id in node.layout_dom_children().iter().copied() {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            build_inline_layout_recursive(
                                builder,
                                nodes,
                                parent_id,
                                child_id,
                                collapse_mode,
                                text_transform,
                                root_line_height,
                                ws,
                            );
                        }
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if is_replaced_element(tag_name)
                            || *tag_name == local_name!("input")
                            || *tag_name == local_name!("textarea")
                            || *tag_name == local_name!("button")
                        {
                            ws.before_inline_box(builder, box_kind);
                            builder.push_inline_box(InlineBox {
                                id: node_id.as_u64(),
                                kind: box_kind,
                                // Overridden by push_inline_box method
                                index: 0,
                                // Width and height are set during layout
                                width: 0.0,
                                height: 0.0,
                            });
                        } else if *tag_name == local_name!("br") {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            // TODO: update span id for br spans
                            builder.push_style_modification_span(&[]);
                            ws.push_break(builder);
                            builder.pop_style_span();
                        } else {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            let mut style = node
                                .primary_styles()
                                .map(|s| stylo_to_parley::style(node.id, &s))
                                .unwrap_or_default();

                            // dbg!(&style);

                            let font_size = style.font_size;

                            // Floor the line-height of the span by the line-height of the inline context
                            // See https://www.w3.org/TR/CSS21/visudet.html#line-height
                            style.line_height = parley::LineHeight::Absolute(
                                resolve_line_height(style.line_height, font_size)
                                    .max(root_line_height),
                            );

                            // dbg!(node_id);
                            // dbg!(&style);

                            builder.push_style_span(style);

                            if let Some(before_id) = node.before() {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    before_id,
                                    collapse_mode,
                                    text_transform,
                                    root_line_height,
                                    ws,
                                );
                            }

                            for child_id in node.layout_dom_children().iter().copied() {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    child_id,
                                    collapse_mode,
                                    text_transform,
                                    root_line_height,
                                    ws,
                                );
                            }
                            if let Some(after_id) = node.after() {
                                build_inline_layout_recursive(
                                    builder,
                                    nodes,
                                    node_id,
                                    after_id,
                                    collapse_mode,
                                    text_transform,
                                    root_line_height,
                                    ws,
                                );
                            }

                            builder.pop_style_span();
                        }
                    }
                    // Inline box
                    (_, _) => {
                        ws.before_inline_box(builder, box_kind);
                        builder.push_inline_box(InlineBox {
                            id: node_id.as_u64(),
                            kind: box_kind,
                            // Overridden by push_inline_box method
                            index: 0,
                            // Width and height are set during layout
                            width: 0.0,
                            height: 0.0,
                        });
                    }
                };
            }
            NodeData::Text(data) => {
                // Keep the styling element for painting, and retain the text
                // node's identity so inspection can recover its actual glyph bounds.
                builder.push_style_modification_span(&[StyleProperty::Brush(TextBrush {
                    id: parent_id,
                    text_node: Some(node_id),
                })]);

                // TODO: optimize case transforms to be non-allocating
                match parent_text_transform {
                    TextTransform::UPPERCASE => {
                        let upper = data.content.to_uppercase();
                        ws.push_text(builder, &upper, collapse_mode);
                    }
                    TextTransform::LOWERCASE => {
                        let lower = data.content.to_lowercase();
                        ws.push_text(builder, &lower, collapse_mode);
                    }
                    _ => {
                        ws.push_text(builder, &data.content, collapse_mode);
                    }
                }
                builder.pop_style_span();
            }
            NodeData::Comment { .. } | NodeData::ShadowRoot(_) => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}
