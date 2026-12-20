use crate::Document;
use blitz_traits::events::{
    BlitzInputEvent, BlitzPointerEvent, BlitzPointerId, DomEvent, DomEventData, EventState, Point,
    PointerCoords, UiEvent,
};
use blitz_traits::node_id::NodeId;
use std::collections::VecDeque;

pub trait EventHandler {
    fn handle_event(
        &mut self,
        chain: &[NodeId],
        event: &mut DomEvent,
        doc: &mut dyn Document,
        event_state: &mut EventState,
    );
}

pub struct NoopEventHandler;
impl EventHandler for NoopEventHandler {
    fn handle_event(
        &mut self,
        _chain: &[NodeId],
        _event: &mut DomEvent,
        _doc: &mut dyn Document,
        _event_state: &mut EventState,
    ) {
        // Do nothing
    }
}

pub struct EventDriver<'doc, Handler: EventHandler> {
    doc: &'doc mut dyn Document,
    handler: Handler,
    queue: VecDeque<DomEvent>,
}

impl<'doc, Handler: EventHandler> EventDriver<'doc, Handler> {
    pub fn new(doc: &'doc mut dyn Document, handler: Handler) -> Self {
        EventDriver {
            doc,
            handler,
            queue: VecDeque::with_capacity(4),
        }
    }

    pub fn handle_pointer_move(&mut self, event: &BlitzPointerEvent) -> Option<NodeId> {
        let mut doc = self.doc.inner_mut();

        let prev_hover_node_id = doc.hover_node_id;
        let changed = doc.set_hover_to(event.page_x(), event.page_y());
        let hover_node_id = doc.hover_node_id;

        drop(doc);

        self.dispatch_pointer_move(event, prev_hover_node_id, hover_node_id, changed)
    }

    /// Dispatch pointer movement to a semantic node that the caller already
    /// resolved, without selecting a second target by coordinate hit testing.
    pub fn handle_pointer_move_to_node(
        &mut self,
        event: &BlitzPointerEvent,
        node_id: NodeId,
    ) -> Option<NodeId> {
        let mut doc = self.doc.inner_mut();

        let prev_hover_node_id = doc.hover_node_id;
        let changed = doc.set_hover_to_node(node_id, event.page_x(), event.page_y());
        let hover_node_id = doc.hover_node_id;

        drop(doc);

        self.dispatch_pointer_move(event, prev_hover_node_id, hover_node_id, changed)
    }

    fn dispatch_pointer_move(
        &mut self,
        event: &BlitzPointerEvent,
        prev_hover_node_id: Option<NodeId>,
        hover_node_id: Option<NodeId>,
        changed: bool,
    ) -> Option<NodeId> {
        if !changed {
            return prev_hover_node_id;
        }

        let doc = self.doc.inner();
        let mut old_chain = prev_hover_node_id
            .map(|id| doc.node_chain(id))
            .unwrap_or_default();
        let mut new_chain = hover_node_id
            .map(|id| doc.node_chain(id))
            .unwrap_or_default();
        old_chain.reverse();
        new_chain.reverse();

        // Find the difference in the node chain of the last hovered objected and the newest
        let old_len = old_chain.len();
        let new_len = new_chain.len();

        let first_difference_index = old_chain
            .iter()
            .zip(&new_chain)
            .position(|(old, new)| old != new)
            .unwrap_or_else(|| old_len.min(new_len));

        drop(doc);

        let is_mouse = event.is_mouse();

        if let Some(target) = prev_hover_node_id {
            self.handle_dom_event(
                DomEvent::new(target, DomEventData::PointerOut(event.clone()))
                    .with_related_target(hover_node_id),
            );
            if is_mouse {
                self.handle_dom_event(
                    DomEvent::new(target, DomEventData::MouseOut(event.clone()))
                        .with_related_target(hover_node_id),
                );
            }

            // Send an mouseleave event to all old elements on the chain
            for node_id in old_chain
                .get(first_difference_index..)
                .unwrap_or(&[])
                .iter()
            {
                self.handle_dom_event(
                    DomEvent::new(*node_id, DomEventData::PointerLeave(event.clone()))
                        .with_related_target(hover_node_id),
                );
                if is_mouse {
                    self.handle_dom_event(
                        DomEvent::new(*node_id, DomEventData::MouseLeave(event.clone()))
                            .with_related_target(hover_node_id),
                    );
                }
            }
        }

        if let Some(target) = hover_node_id {
            self.handle_dom_event(
                DomEvent::new(target, DomEventData::PointerOver(event.clone()))
                    .with_related_target(prev_hover_node_id),
            );

            if is_mouse {
                self.handle_dom_event(
                    DomEvent::new(target, DomEventData::MouseOver(event.clone()))
                        .with_related_target(prev_hover_node_id),
                );
            }

            // Send an mouseenter event to all new elements on the chain
            for node_id in new_chain
                .get(first_difference_index..)
                .unwrap_or(&[])
                .iter()
            {
                self.handle_dom_event(
                    DomEvent::new(*node_id, DomEventData::PointerEnter(event.clone()))
                        .with_related_target(prev_hover_node_id),
                );

                if is_mouse {
                    self.handle_dom_event(
                        DomEvent::new(*node_id, DomEventData::MouseEnter(event.clone()))
                            .with_related_target(prev_hover_node_id),
                    );
                }
            }
        }

        hover_node_id
    }

    pub fn handle_ui_event(&mut self, event: UiEvent) {
        self.handle_ui_event_inner(event, None);
    }

    /// Dispatch input to a DOM node that automation already resolved.
    ///
    /// Window input remains coordinate hit-tested through [`Self::handle_ui_event`].
    /// A semantic driver has already selected its target by node id, and may be
    /// operating without fonts or a compositor, so hit-testing its synthetic
    /// coordinate would either choose a different node or reject a flat one.
    pub fn handle_ui_event_to_node(&mut self, event: UiEvent, node_id: NodeId) {
        self.handle_ui_event_inner(event, Some(node_id));
    }

    fn handle_ui_event_inner(&mut self, event: UiEvent, forced_target: Option<NodeId>) {
        let doc = self.doc.inner();

        let mut should_clear_hover = false;
        let mut hover_node_id = doc.hover_node_id;
        let focussed_node_id = doc.focus_node_id;
        drop(doc);

        let mut click_detail = 0;

        // Update document input state (hover, focus, active, etc)
        match &event {
            UiEvent::PointerMove(event) => {
                hover_node_id = forced_target
                    .and_then(|node_id| self.handle_pointer_move_to_node(event, node_id))
                    .or_else(|| self.handle_pointer_move(event));
            }
            UiEvent::PointerDown(event) => {
                hover_node_id = forced_target
                    .and_then(|node_id| self.handle_pointer_move_to_node(event, node_id))
                    .or_else(|| self.handle_pointer_move(event));
                let mut doc = self.doc.inner_mut();
                click_detail = crate::events::pointer::record_pointer_down(
                    &mut doc,
                    event.page_x(),
                    event.page_y(),
                );
                doc.active_node();
                doc.set_mousedown_node_id(hover_node_id);
            }
            UiEvent::PointerUp(event) => {
                hover_node_id = forced_target
                    .and_then(|node_id| self.handle_pointer_move_to_node(event, node_id))
                    .or_else(|| self.handle_pointer_move(event));
                let mut doc = self.doc.inner_mut();
                if doc.mousedown_node_id.is_some() {
                    click_detail = i32::from(doc.click_count.max(1));
                }
                doc.unactive_node();

                if event.is_primary && matches!(event.id, BlitzPointerId::Finger(_)) {
                    should_clear_hover = true;
                }
            }
            UiEvent::PointerCancel(event) => {
                hover_node_id = forced_target
                    .and_then(|node_id| self.handle_pointer_move_to_node(event, node_id))
                    .or_else(|| self.handle_pointer_move(event));
                let mut doc = self.doc.inner_mut();
                doc.unactive_node();
                doc.set_mousedown_node_id(None);

                if event.is_primary && matches!(event.id, BlitzPointerId::Finger(_)) {
                    should_clear_hover = true;
                }
            }
            _ => {}
        };

        let target = match event {
            UiEvent::PointerMove(_) => hover_node_id,
            UiEvent::PointerUp(_) => hover_node_id,
            UiEvent::PointerDown(_) => hover_node_id,
            UiEvent::PointerCancel(_) => hover_node_id,
            UiEvent::Wheel(_) => hover_node_id,
            UiEvent::KeyUp(_) => focussed_node_id,
            UiEvent::KeyDown(_) => focussed_node_id,
            UiEvent::Ime(_) => focussed_node_id,
            UiEvent::AppleStandardKeybinding(_) => focussed_node_id,
        };
        // Fall back to the root element. A document without a root element (e.g. an
        // empty iframe sub-document) has no event target, so there is nothing to do.
        let Some(target) = target.or_else(|| self.doc.inner().try_root_element().map(|el| el.id))
        else {
            return;
        };

        match event {
            UiEvent::PointerMove(data) => {
                self.handle_pointer_event(
                    target,
                    data,
                    0,
                    DomEventData::PointerMove,
                    Some(DomEventData::MouseMove),
                    DomEventData::TouchMove,
                );
            }
            UiEvent::PointerUp(data) => {
                self.handle_pointer_event(
                    target,
                    data,
                    click_detail,
                    DomEventData::PointerUp,
                    Some(DomEventData::MouseUp),
                    DomEventData::TouchEnd,
                );
            }
            UiEvent::PointerDown(data) => {
                self.handle_pointer_event(
                    target,
                    data,
                    click_detail,
                    DomEventData::PointerDown,
                    Some(DomEventData::MouseDown),
                    DomEventData::TouchStart,
                );
            }
            UiEvent::PointerCancel(data) => {
                // `pointercancel` has no mouse-compatibility event, but does
                // generate a `touchcancel` for touch-like inputs.
                self.handle_pointer_event(
                    target,
                    data,
                    0,
                    DomEventData::PointerCancel,
                    None::<fn(BlitzPointerEvent) -> DomEventData>,
                    DomEventData::TouchCancel,
                );
            }
            UiEvent::Wheel(data) => {
                self.handle_dom_event(DomEvent::new(target, DomEventData::Wheel(data)))
            }
            UiEvent::KeyUp(data) => {
                self.handle_dom_event(DomEvent::new(target, DomEventData::KeyUp(data)))
            }
            UiEvent::KeyDown(data) => self.handle_key_down(target, data),
            UiEvent::Ime(data) => {
                self.handle_dom_event(DomEvent::new(target, DomEventData::Ime(data)))
            }
            UiEvent::AppleStandardKeybinding(data) => {
                let mut dom_event =
                    DomEvent::new(target, DomEventData::AppleStandardKeybinding(data));
                self.run_default_action(&mut dom_event);
                self.process_queue();
            }
        };

        // Update document input state (hover, focus, active, etc)
        if should_clear_hover {
            self.doc.inner_mut().clear_hover();
        }
    }

    pub fn handle_dom_event(&mut self, event: DomEvent) {
        self.queue.push_back(event);
        self.process_queue();
    }

    /// `keydown`, then the legacy `keypress` a key that produces a character (or Enter)
    /// also fires, then the default action (typing the key) unless either was cancelled.
    /// Pages submit search boxes and forms from `keypress`; without it Enter only ever
    /// reaches the text control and types a line break.
    fn handle_key_down(&mut self, target: NodeId, data: blitz_traits::events::BlitzKeyEvent) {
        use keyboard_types::{Key, Modifiers};
        let fires_keypress = !data.is_composing
            && !data.modifiers.intersects(Modifiers::CONTROL | Modifiers::META)
            && match &data.key {
                Key::Enter => true,
                Key::Character(text) => !text.is_empty(),
                _ => false,
            };
        let mut key_event = DomEvent::new(target, DomEventData::KeyDown(data.clone()));
        let mut event_state = self.run_handler_event(&mut key_event, EventState::default());
        // A keydown listener can remove the target; keypress then has nowhere to go.
        if fires_keypress
            && !event_state.is_cancelled()
            && self.doc.inner().get_node(target).is_some()
        {
            let mut press_event = DomEvent::new(target, DomEventData::KeyPress(data));
            event_state = self.run_handler_event(&mut press_event, event_state);
        }
        if !event_state.is_cancelled() && self.doc.inner().get_node(target).is_some() {
            self.run_default_action(&mut key_event);
        }
        self.process_queue();
    }

    fn handle_pointer_event(
        &mut self,
        target: NodeId,
        data: BlitzPointerEvent,
        detail: i32,
        make_ptr_data: impl FnOnce(BlitzPointerEvent) -> DomEventData,
        make_mouse_data: Option<impl FnOnce(BlitzPointerEvent) -> DomEventData>,
        make_touch_data: impl FnOnce(BlitzPointerEvent) -> DomEventData,
    ) {
        let mut ptr_event = DomEvent::new(target, make_ptr_data(data.clone())).with_detail(detail);
        let mut event_state = EventState::default();
        event_state = self.run_handler_event(&mut ptr_event, event_state);

        // Generate the corresponding compatibility event (mouse events for the
        // mouse, touch events for fingers and pen/stylus input) and expose it to
        // script. The default action is always run on the pointer event so that
        // the shell layer and default actions remain pointer-based.
        //
        // `pointercancel` has no mouse equivalent, so `make_mouse_data` is `None`
        // in that case and no mouse event is generated.
        if !event_state.is_cancelled() {
            if data.is_mouse() {
                if let Some(make_mouse_data) = make_mouse_data {
                    let mut mouse_event =
                        DomEvent::new(target, make_mouse_data(data)).with_detail(detail);
                    event_state = self.run_handler_event(&mut mouse_event, event_state);
                }
            } else if data.is_finger() || data.is_pen() {
                let mut touch_event = DomEvent::new(target, make_touch_data(data));
                event_state = self.run_handler_event(&mut touch_event, event_state);
            }
        }

        if !event_state.is_cancelled() {
            self.run_default_action(&mut ptr_event);
        }
        self.process_queue();
    }

    fn process_queue(&mut self) {
        while let Some(mut event) = self.queue.pop_front() {
            // A preceding listener can remove the target of a queued event.
            if self.doc.inner().get_node(event.target).is_none() {
                continue;
            }
            // HTML runs a click's *pre-click activation steps* before the event
            // is dispatched, so a checkbox or radio has already taken its new
            // value by the time any listener runs. Doing it afterwards -- as
            // the default action, with everything else -- hands `click`
            // listeners the value from before the press, which reads as a
            // control that responds to every second press. Cancelling the click
            // runs the canceled activation steps and puts it back.
            let activation = match event.data {
                DomEventData::Click(_) => {
                    self.doc.inner_mut().run_pre_click_activation(event.target)
                }
                _ => None,
            };

            let event_state = self.run_handler_event(&mut event, EventState::default());
            if event_state.is_cancelled() {
                if let Some(activation) = activation {
                    self.doc.inner_mut().undo_pre_click_activation(activation);
                }
            } else {
                if let Some(target) = activation.and_then(|activation| activation.notification_target)
                {
                    self.queue_checkable_events(target);
                }
                self.run_default_action(&mut event);
            }
        }
    }

    fn queue_checkable_events(&mut self, target: NodeId) {
        let doc = self.doc.inner();
        if !doc.script_node_is_connected(target) {
            return;
        }
        let Some(checked) = doc
            .get_node(target)
            .and_then(|node| node.element_data())
            .and_then(|element| element.checkbox_input_checked())
        else {
            return;
        };
        let data = BlitzInputEvent {
            value: checked.to_string(),
        };
        self.queue
            .push_back(DomEvent::new(target, DomEventData::Input(data.clone())));
        self.queue
            .push_back(DomEvent::new(target, DomEventData::Change(data)));
    }

    fn adjust_element_coords(
        &self,
        target: NodeId,
        coords: &PointerCoords,
        element: &mut Point<f32>,
    ) {
        if let Some(rect) = self.doc.inner().get_client_bounding_rect(target) {
            element.x = coords.client_x - rect.x as f32;
            element.y = coords.client_y - rect.y as f32;
        }
    }

    fn run_handler_event(
        &mut self,
        event: &mut DomEvent,
        initial_event_state: EventState,
    ) -> EventState {
        let chain = if event.bubbles {
            let doc = self.doc.inner();
            doc.node_chain(event.target)
        } else {
            vec![event.target]
        };

        match &mut event.data {
            DomEventData::PointerMove(data)
            | DomEventData::PointerDown(data)
            | DomEventData::PointerUp(data)
            | DomEventData::PointerCancel(data)
            | DomEventData::PointerEnter(data)
            | DomEventData::PointerLeave(data)
            | DomEventData::PointerOver(data)
            | DomEventData::PointerOut(data)
            | DomEventData::MouseMove(data)
            | DomEventData::MouseDown(data)
            | DomEventData::MouseUp(data)
            | DomEventData::MouseEnter(data)
            | DomEventData::MouseLeave(data)
            | DomEventData::MouseOver(data)
            | DomEventData::MouseOut(data)
            | DomEventData::TouchStart(data)
            | DomEventData::TouchEnd(data)
            | DomEventData::TouchMove(data)
            | DomEventData::TouchCancel(data)
            | DomEventData::Click(data)
            | DomEventData::ContextMenu(data)
            | DomEventData::DoubleClick(data) => {
                self.adjust_element_coords(event.target, &data.coords, &mut data.element)
            }
            DomEventData::Wheel(data) => {
                self.adjust_element_coords(event.target, &data.coords, &mut data.element)
            }
            _ => {}
        }

        let mut event_state = initial_event_state;
        self.handler
            .handle_event(&chain, event, self.doc, &mut event_state);

        event_state
    }

    fn run_default_action(&mut self, event: &mut DomEvent) {
        let mut doc = self.doc.inner_mut();
        doc.handle_dom_event(event, |new_evt| self.queue.push_back(new_evt));
    }
}
