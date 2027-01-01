use std::collections::HashSet;
use eframe::egui::{self, Color32};
use crate::input::state::InputStateInner;
use crate::profiles::next_temp_name;
use crate::session::display::SessionDisplay;
use crate::util::next_instance_color;


use crate::session::instance::{Instance, InstanceId};


pub struct Session {
    pub displays: Vec<SessionDisplay>,
    pub selected: usize,
    next_instance_id: u64,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            displays: vec![SessionDisplay::default()],
            selected: 0,
            next_instance_id: 0,
        }
    }
}

impl Session {
    fn all_instances(&self) -> impl Iterator<Item = &Instance> {
        self.displays.iter().flat_map(|display| &display.instances)
    }

    fn all_instances_mut(&mut self) -> impl Iterator<Item = &mut Instance> {
        self.displays
            .iter_mut()
            .flat_map(|display| &mut display.instances)
    }

    pub fn instance_mut_by_id(&mut self, id: InstanceId) -> Option<&mut Instance> {
        self.all_instances_mut().find(|instance| instance.id == id)
    }

    pub fn selected_display(&mut self) -> &mut SessionDisplay {
        &mut self.displays[self.selected]
    }

    pub fn selected_display_mut(&mut self) -> &mut SessionDisplay {
        &mut self.displays[self.selected]
    }

    pub fn add_instance(&mut self) -> InstanceId {
        let profname = next_temp_name(&self.used_profile_names(None));
        let id = InstanceId(self.next_instance_id);
        self.next_instance_id += 1;
        let display = self.selected_display_mut();
        let used: Vec<Color32> = display
            .instances
            .iter()
            .map(|instance| instance.color)
            .collect();
        let color = next_instance_color(&used);
        display.instances.push(Instance {
            id,
            devices: Vec::new(),
            audio_device: None,
            profname,
            color,
            custom_launch_arg: String::new(),
            launch_data: None,
        });
        id
    }

    pub fn remove_instance(&mut self, in_state: &mut InputStateInner, id: InstanceId) {
        for display in &mut self.displays {
            if let Some(i) = display
                .instances
                .iter()
                .position(|instance| instance.id == id)
            {
                let mut instance = display.instances.remove(i);
                instance
                    .devices
                    .iter_mut()
                    .for_each(|d| d.pre_drop_nofix(in_state));
                in_state.fix_users();
                break;
            }
        }
        self.condense_empty();
    }

    pub fn swap(&mut self, a: InstanceId, b: InstanceId) {
        let instances = &mut self.displays[self.selected].instances;
        if let (Some(ia), Some(ib)) = (
            instances.iter().position(|instance| instance.id == a),
            instances.iter().position(|instance| instance.id == b),
        ) {
            instances.swap(ia, ib);
        }
    }

    pub fn used_profile_names(&self, exclude: Option<InstanceId>) -> HashSet<String> {
        self.all_instances()
            .filter(|instance| Some(instance.id) != exclude)
            .map(|instance| instance.profname.clone())
            .collect()
    }

    pub fn remove_selected_display(&mut self) {
        self.displays.remove(self.selected);
        self.selected = self.selected.min(self.displays.len() - 1);
    }

    fn condense_empty(&mut self) {
        let mut i = 0;
        while i < self.displays.len() {
            if i != self.selected && self.displays[i].is_empty() {
                self.displays.remove(i);
                if i < self.selected {
                    self.selected -= 1;
                }
            } else {
                i += 1;
            }
        }
    }

    pub fn can_launch(&self) -> bool {
        self.all_instances().next().is_some()
    }
}


pub fn dnd_drag_source<R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    payload: InstanceId,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let is_being_dragged = ui.ctx().is_being_dragged(id);

    if is_being_dragged {
        egui::DragAndDrop::set_payload(ui.ctx(), payload);

        let layer_id = egui::LayerId::new(egui::Order::Tooltip, id);
        let egui::InnerResponse { inner, response } =
            ui.scope_builder(egui::UiBuilder::new().layer_id(layer_id), add_contents);

        if let Some(pointer_pos) = ui.ctx().pointer_interact_pos() {
            let delta = pointer_pos - response.rect.left_top() - egui::vec2(12.0, 12.0);
            ui.ctx().transform_layer_shapes(
                layer_id,
                egui::emath::TSTransform::from_translation(delta),
            );
        }

        egui::InnerResponse::new(inner, response)
    } else {
        ui.scope(add_contents)
    }
}
