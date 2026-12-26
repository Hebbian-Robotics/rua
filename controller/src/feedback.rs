use std::collections::VecDeque;

pub enum Delivery<'a> {
    Sample(&'a str),
    Reply,
    Ordered,
}

// INVARIANT: Replies may pass samples, never lifecycle or logged events. Those
// events also fence coalescing so a pre-transition sample cannot follow them.
pub fn enqueue<T>(
    pending: &mut VecDeque<T>,
    message: T,
    classify: impl Fn(&T) -> Delivery<'_>,
) -> Option<T> {
    let mut position = pending.len();
    match classify(&message) {
        Delivery::Ordered => {}
        Delivery::Reply => {
            while position > 0 && matches!(classify(&pending[position - 1]), Delivery::Sample(_)) {
                position -= 1;
            }
        }
        Delivery::Sample(control_group) => {
            for previous in pending.iter_mut().rev() {
                match classify(previous) {
                    Delivery::Ordered => break,
                    Delivery::Sample(other) if control_group == other => {
                        return Some(std::mem::replace(previous, message));
                    }
                    Delivery::Sample(_) | Delivery::Reply => {}
                }
            }
        }
    }
    pending.insert(position, message);
    None
}
