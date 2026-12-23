//! The core's `Accessibility` over AT-SPI: read the bound target's tree, and
//! act on its elements without the pointer (Action, Component.GrabFocus,
//! EditableText). Generic over the D-Bus seam so it is tested on any OS.

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, ProcessProbe, TargetBinding};
use freefall_client_core::protocol::AxElement;

use crate::atspi::{self, Listed, ObjRef, PRESS_ACTIONS, SAME_PRESS_GAP, SharedFront, Source};

pub struct AtspiAx<S: Source> {
    pub src: S,
    probe: Box<dyn ProcessProbe>,
    /// Objects behind the last tree read (the session re-reads right before acting).
    listed: Vec<Listed>,
    last_target: Option<TargetBinding>,
    /// Full screen on Wayland: AT-SPI extents are window-relative there (no
    /// client knows where a window sits), so they would put elements in the
    /// wrong place of a full-screen frame. Elements then carry no position:
    /// they are pressed by name (`press #N`), never matched to a pixel click.
    pub no_positions: bool,
    /// The presses of the last `SAME_PRESS_GAP`.
    pressed: Vec<(ObjRef, std::time::Instant)>,
    /// When the buttons pressed so far have run their actions.
    takes_effect: Option<std::time::Instant>,
    /// Which window the frames show, when they show one only.
    pub front: Option<SharedFront>,
}

impl<S: Source> AtspiAx<S> {
    pub fn new(src: S, probe: Box<dyn ProcessProbe>) -> Self {
        AtspiAx {
            src,
            probe,
            listed: Vec::new(),
            last_target: None,
            no_positions: false,
            pressed: Vec::new(),
            takes_effect: None,
            front: None,
        }
    }
}

impl<S: Source> Accessibility for AtspiAx<S> {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        let leave_out = self.front.as_ref().map(|f| f.borrow().others.clone());
        let (mut roots, mut listed) = atspi::read_tree(
            &mut self.src,
            target,
            self.probe.as_ref(),
            region,
            frame,
            &leave_out.unwrap_or_default(),
        )?;
        if self.no_positions {
            fn clear(n: &mut AxNode) {
                n.rect = [0, 0, 0, 0];
                n.children.iter_mut().for_each(clear);
            }
            roots.iter_mut().for_each(clear);
            listed.iter_mut().for_each(|l| l.rect = [0, 0, 0, 0]);
        }
        self.listed = listed;
        self.last_target = Some(target);
        Ok(roots)
    }

    fn recheck(
        &mut self,
        target: TargetBinding,
        element: &AxElement,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Option<AxElement> {
        if self.last_target != Some(target) || self.probe.start_time(target.pid) != Some(target.start_time) {
            return None;
        }
        let named = |l: &&Listed| {
            l.role == element.role
                && l.title.as_ref() == element.title.as_ref()
                && l.label.as_ref() == element.label.as_ref()
        };
        let mut alike = self.listed.iter().filter(named);
        let l = if self.no_positions {
            // Only the name tells elements apart: a second one needs the
            // whole tree (and `act` refuses the press).
            alike.next().filter(|_| alike.next().is_none())?
        } else {
            let rect = [element.x, element.y, element.w, element.h];
            alike.find(|l| l.rect == rect)?
        };
        let i = self.src.info(&l.obj).ok()?;
        if i.secure() || !atspi::has_state(&i.states, atspi::state::SHOWING) {
            return None;
        }
        let rect = match (self.no_positions, i.extents) {
            (true, _) => l.rect,
            (false, e) => atspi::to_frame(e?, region, frame),
        };
        let text = |s: &str| (!s.trim().is_empty()).then(|| s.to_string());
        // `act` finds the object by exactly these: any difference (a renamed
        // or moved button) goes through a fresh tree instead.
        if atspi::role(&i.role_name).0 != l.role
            || text(&i.name) != l.title
            || text(&i.description) != l.label
            || rect != l.rect
        {
            return None;
        }
        let enabled =
            atspi::has_state(&i.states, atspi::state::ENABLED) || atspi::has_state(&i.states, atspi::state::SENSITIVE);
        Some(AxElement {
            enabled: (!enabled).then_some(false),
            ..element.clone()
        })
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        if self.last_target != Some(target) || self.probe.start_time(target.pid) != Some(target.start_time) {
            return Err("stale_target".into());
        }
        let rect = [element.x, element.y, element.w, element.h];
        if self.no_positions {
            // Without positions only role and names tell elements apart: two
            // alike ("OK" twice) and neither is pressed.
            let alike = self
                .listed
                .iter()
                .filter(|l| {
                    l.role == element.role
                        && l.title.as_ref() == element.title.as_ref()
                        && l.label.as_ref() == element.label.as_ref()
                })
                .count();
            if alike > 1 {
                return Err("bad_command: several elements have this name; click it instead".into());
            }
        }
        let found = atspi::find(
            &self.listed,
            &element.role,
            element.title.as_ref(),
            element.label.as_ref(),
            rect,
        )
        .ok_or("stale_target")?
        .obj
        .clone();
        // Buttons run their actions in the order they were pressed. Anything
        // else acts at once and would overtake a press still under way.
        let button = matches!(action, AxAction::Press) && element.role == "button";
        if !button {
            std::thread::sleep(self.press_pending());
        }
        if let Some(front) = &self.front {
            front.borrow_mut().acted = Some(std::time::Instant::now());
        }
        match action {
            AxAction::Press => {
                if let Some((_, at)) = self.pressed.iter().rev().find(|(obj, _)| *obj == found) {
                    std::thread::sleep(self.src.repeat_gap(&found).saturating_sub(at.elapsed()));
                }
                let r = self.src.do_action(&found, &PRESS_ACTIONS).map(|_| "ax-press");
                let now = std::time::Instant::now();
                if button && r.is_ok() {
                    self.takes_effect = Some(now + self.src.press_delay(&found));
                }
                self.pressed.retain(|(_, at)| at.elapsed() < SAME_PRESS_GAP);
                self.pressed.push((found, now));
                r
            }
            AxAction::Focus => self.src.grab_focus(&found).map(|_| "ax-focus"),
            AxAction::Insert(text) => self.src.insert_text(&found, text).map(|_| "ax-insert"),
        }
    }

    fn press_pending(&self) -> std::time::Duration {
        self.takes_effect
            .map(|t| t.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default()
    }

    fn active_target(&mut self) -> Option<TargetBinding> {
        atspi::active_app(&mut self.src, self.probe.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atspi::tests::{Alive, FakeBus, obj};
    use freefall_client_core::privacy::element_table;
    use std::collections::HashMap;

    #[test]
    fn acts_on_the_listed_object_and_refuses_stale_ones() {
        let target = TargetBinding { pid: 10, start_time: 7 };
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        let region = [100.0, 100.0, 400.0, 300.0];
        let roots = ax.tree(target, region, [400, 300]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let go = table.iter().find(|e| e.title.as_deref() == Some("Go")).unwrap().clone();
        let name = table
            .iter()
            .find(|e| e.title.as_deref() == Some("Name"))
            .unwrap()
            .clone();
        assert_eq!(ax.act(target, &go, &AxAction::Press), Ok("ax-press"));
        assert_eq!(ax.act(target, &name, &AxAction::Focus), Ok("ax-focus"));
        assert_eq!(ax.act(target, &name, &AxAction::Insert("hi".into())), Ok("ax-insert"));
        assert_eq!(
            ax.src.acted,
            vec![
                ("press".into(), obj(":1.5", "/go")),
                ("focus".into(), obj(":1.5", "/name")),
                ("insert hi".into(), obj(":1.5", "/name"))
            ]
        );
        let mut moved = go.clone();
        moved.x += 5;
        assert_eq!(ax.act(target, &moved, &AxAction::Press), Err("stale_target".into()));
        let other = TargetBinding { pid: 20, start_time: 9 };
        assert_eq!(ax.act(other, &go, &AxAction::Press), Err("stale_target".into()));
        // A password field is never in the table, so it can not be typed into.
        let pw = AxElement {
            role: "field".into(),
            title: Some("Password".into()),
            x: 10,
            y: 40,
            w: 200,
            h: 24,
            ..Default::default()
        };
        assert_eq!(
            ax.act(target, &pw, &AxAction::Insert("x".into())),
            Err("stale_target".into())
        );
    }

    #[test]
    fn typing_waits_for_a_button_that_works_late() {
        let late = std::time::Duration::from_millis(80);
        let target = TargetBinding { pid: 10, start_time: 7 };
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        ax.src.press_delay = late;
        let roots = ax.tree(target, [100.0, 100.0, 400.0, 300.0], [400, 300]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let named = |n: &str| table.iter().find(|e| e.title.as_deref() == Some(n)).unwrap().clone();
        assert!(ax.press_pending().is_zero());
        ax.act(target, &named("Go"), &AxAction::Press).unwrap();
        assert!(!ax.press_pending().is_zero());
        let start = std::time::Instant::now();
        ax.act(target, &named("Name"), &AxAction::Insert("hi".into())).unwrap();
        assert!(start.elapsed() >= late / 2, "{:?}", start.elapsed());
        assert!(ax.press_pending().is_zero());
    }

    #[test]
    fn the_same_button_waits_also_after_another_one() {
        let target = TargetBinding { pid: 10, start_time: 7 };
        let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
        let roots = ax.tree(target, [100.0, 100.0, 400.0, 300.0], [400, 300]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let named = |n: &str| table.iter().find(|e| e.title.as_deref() == Some(n)).unwrap().clone();
        let start = std::time::Instant::now();
        ax.act(target, &named("Go"), &AxAction::Press).unwrap();
        ax.act(target, &named("Name"), &AxAction::Press).unwrap();
        assert!(start.elapsed() < SAME_PRESS_GAP / 2, "another object does not wait");
        ax.act(target, &named("Go"), &AxAction::Press).unwrap();
        assert!(start.elapsed() >= SAME_PRESS_GAP, "{:?}", start.elapsed());
    }

    #[test]
    fn a_recheck_reads_one_object_and_gives_up_on_any_difference() {
        use crate::atspi::state;
        let target = TargetBinding { pid: 10, start_time: 7 };
        let region = [100.0, 100.0, 400.0, 300.0];
        let frame = [400, 300];
        let go_obj = obj(":1.5", "/go");
        let fresh = |no_positions: bool| {
            let mut ax = AtspiAx::new(FakeBus::fixture(), Box::new(Alive(HashMap::from([(10, 7)]))));
            ax.no_positions = no_positions;
            let roots = ax.tree(target, region, frame).unwrap();
            let (table, _) = element_table(&roots, target, frame);
            let go = table.iter().find(|e| e.title.as_deref() == Some("Go")).unwrap().clone();
            ax.src.info_reads.clear();
            (ax, go)
        };
        for no_positions in [false, true] {
            let (mut ax, go) = fresh(no_positions);
            assert_eq!(ax.recheck(target, &go, region, frame), Some(go.clone()));
            assert_eq!(ax.src.info_reads, vec![go_obj.clone()], "only the button itself");
            assert_eq!(ax.act(target, &go, &AxAction::Press), Ok("ax-press"));

            // Greyed out meanwhile: said so, and the session refuses the press.
            ax.src.nodes.get_mut(&go_obj).unwrap().0.states = vec![1 << state::SHOWING, 0];
            assert_eq!(ax.recheck(target, &go, region, frame).unwrap().enabled, Some(false));
            // Hidden, renamed or turned into a password field: the tree decides.
            ax.src.nodes.get_mut(&go_obj).unwrap().0.states = vec![1 << state::ENABLED, 0];
            assert_eq!(ax.recheck(target, &go, region, frame), None);
            let (mut ax, go) = fresh(no_positions);
            ax.src.nodes.get_mut(&go_obj).unwrap().0.name = "Delete".into();
            assert_eq!(ax.recheck(target, &go, region, frame), None);
            let (mut ax, go) = fresh(no_positions);
            ax.src.nodes.get_mut(&go_obj).unwrap().0.role = crate::atspi::ROLE_PASSWORD_TEXT;
            assert_eq!(ax.recheck(target, &go, region, frame), None);
            // Another process, or the same pid reused.
            let other = TargetBinding { pid: 10, start_time: 8 };
            assert_eq!(ax.recheck(other, &go, region, frame), None);
        }
        let (mut ax, go) = fresh(false);
        ax.src.nodes.get_mut(&go_obj).unwrap().0.extents = Some([0, 0, 5, 5]);
        assert_eq!(ax.recheck(target, &go, region, frame), None, "moved");
        // Two alike without positions: never picked by itself.
        let (mut ax, go) = fresh(true);
        let twin = ax.listed.iter().find(|l| l.obj == go_obj).unwrap().clone();
        ax.listed.push(twin);
        assert_eq!(ax.recheck(target, &go, region, frame), None);
    }
}
