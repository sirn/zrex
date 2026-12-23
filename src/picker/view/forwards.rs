use super::super::forwards::ForwardsView;

pub(super) fn bindings(view: &ForwardsView) -> &'static [(&'static str, &'static str)] {
    if view.custom_input.is_some() {
        &[("enter", "start"), ("^u", "clear"), ("esc", "cancel")]
    } else if view.loading {
        &[("r", "refresh"), ("esc", "close")]
    } else if view.selected_forward().is_some() {
        if view.can_open_selected() {
            &[
                ("o", "open"),
                ("d", "close"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "close"),
            ]
        } else {
            &[
                ("d", "close"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "close"),
            ]
        }
    } else if let Some(port) = view.selected_port() {
        if view.is_port_forwarded(port.port) {
            &[
                ("o", "open"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "close"),
            ]
        } else {
            &[
                ("enter", "forward"),
                ("o", "open"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "close"),
            ]
        }
    } else {
        &[
            ("n", "custom"),
            ("a", "ssh-agent"),
            ("r", "refresh"),
            ("esc", "close"),
        ]
    }
}
