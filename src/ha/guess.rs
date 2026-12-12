//! Keys answer a press at once: after a toggle, turn_on or turn_off, a key
//! shows the state the entity is going to, before Home Assistant reports it.
//! Some devices (a lamp fading in) only report once they've finished.
//!
//! - Within `LONGEST` of the press, a report of the state from before the
//!   press is taken as not caught up yet, and kept aside.
//! - Any other report (the expected state, "unavailable"...) replaces the
//!   guess at once.
//! - A refused call, or no report of the change within `LONGEST`, puts back
//!   Home Assistant's latest real state.

use super::Entity;
use crate::model::{lock, Shared};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const LONGEST: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(10) };

/// An entity showing a state Home Assistant hasn't reported yet.
pub(crate) struct Guess {
    /// Tells this guess from a later one on the same entity.
    number: u64,
    /// The state before the press: reports of it are taken as stale.
    before: String,
    /// Home Assistant's latest real report, put back if the guess fails.
    real: Option<Entity>,
    until: Instant,
}

static NUMBERS: AtomicU64 = AtomicU64::new(0);

/// The state a service leaves an on/off entity in, or None when it can't be
/// told (another kind of entity, a service for another domain, data that
/// might change the outcome, several entities).
pub(super) fn expected(entity_id: &str, service: &str, real: &Entity) -> Option<&'static str> {
    let domain = super::domain_of(entity_id);
    if !matches!(domain, "light" | "switch" | "input_boolean" | "fan" | "siren" | "humidifier" | "automation") {
        return None;
    }
    if entity_id.contains(',') || entity_id.contains(' ') {
        return None;
    }
    let service = match service.split_once('.') {
        Some((d, s)) if d == domain => s,
        Some(_) => return None,
        None => service,
    };
    let on = match real.state.as_str() {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    match service {
        "toggle" => Some(if on { "off" } else { "on" }),
        "turn_on" => Some("on"),
        "turn_off" => Some("off"),
        _ => None,
    }
}

/// Shows `state` on `entity_id` now, until Home Assistant confirms or
/// contradicts it. Returns the guess's number, for `failed` and `expire`.
pub(super) fn show(shared: &Arc<Shared>, entity_id: &str, real: Entity, state: &str) -> u64 {
    let number = NUMBERS.fetch_add(1, Ordering::SeqCst) + 1;
    let mut shown = real.clone();
    shown.state = state.to_string();
    let guess = Guess { number, before: real.state.clone(), real: Some(real), until: Instant::now() + LONGEST };
    lock(&shared.ha.guesses).insert(entity_id.to_string(), guess);
    lock(&shared.ha.entities).insert(entity_id.to_string(), shown);
    crate::pad::wake();
    shared.touch_soon();
    let (keeper, id) = (Arc::downgrade(shared), entity_id.to_string());
    std::thread::spawn(move || {
        std::thread::sleep(LONGEST);
        if let Some(shared) = keeper.upgrade() {
            undo(&shared, &id, Some(number));
        }
    });
    number
}

/// The real state for `entity_id` while guessing: None when nothing is guessed.
pub(super) fn real_state(shared: &Shared, entity_id: &str) -> Option<Option<Entity>> {
    lock(&shared.ha.guesses).get(entity_id).map(|g| g.real.clone())
}

/// Puts back the real state, if guess `number` is still the one shown (or
/// whatever guess is shown, with None).
pub(super) fn undo(shared: &Shared, entity_id: &str, number: Option<u64>) {
    let mut guesses = lock(&shared.ha.guesses);
    if guesses.get(entity_id).is_none_or(|g| number.is_some_and(|n| g.number != n)) {
        return;
    }
    let Some(guess) = guesses.remove(entity_id) else { return };
    drop(guesses);
    let mut entities = lock(&shared.ha.entities);
    match guess.real {
        Some(real) => {
            entities.insert(entity_id.to_string(), real);
        }
        None => {
            entities.remove(entity_id);
        }
    }
    drop(entities);
    crate::pad::wake();
    shared.touch_soon();
}

/// A report for an entity: whether to show it (true), or keep showing the
/// guess because the report hasn't caught up with the press yet (false).
pub(super) fn report(shared: &Shared, entity_id: &str, reported: Option<&Entity>) -> bool {
    let mut guesses = lock(&shared.ha.guesses);
    let Some(guess) = guesses.get_mut(entity_id) else { return true };
    let stale = Instant::now() < guess.until && reported.is_some_and(|e| e.state == guess.before);
    if stale {
        guess.real = reported.cloned();
        return false;
    }
    guesses.remove(entity_id);
    true
}

/// Fresh states for everything: they're the truth, so guesses end.
pub(super) fn forget_all(shared: &Shared) {
    lock(&shared.ha.guesses).clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entity(state: &str) -> Entity {
        Entity { state: state.into(), name: "Bed lamp".into(), ..Default::default() }
    }

    fn house(state: &str) -> Arc<Shared> {
        let (shared, _opened) = Shared::new(crate::model::Config::default(), true);
        shared.ha.pretend_ready();
        lock(&shared.ha.entities).insert("light.bed".into(), entity(state));
        shared
    }

    fn shown(shared: &Shared) -> String {
        lock(&shared.ha.entities)["light.bed"].state.clone()
    }

    /// What Home Assistant's `state_changed` event carries.
    fn reports(shared: &Shared, state: &str) {
        super::super::store_change(shared, &json!({"data": {"entity_id": "light.bed",
            "new_state": {"entity_id": "light.bed", "state": state, "attributes": {"friendly_name": "Bed lamp"}}}}));
    }

    #[test]
    fn knows_where_a_service_takes_an_on_off_entity() {
        assert_eq!(expected("light.bed", "toggle", &entity("off")), Some("on"));
        assert_eq!(expected("light.bed", "toggle", &entity("on")), Some("off"));
        assert_eq!(expected("light.bed", "light.turn_on", &entity("off")), Some("on"));
        assert_eq!(expected("switch.fan", "turn_off", &entity("on")), Some("off"));
        // Can't tell: unknown state, other kinds, other domains, other services.
        assert_eq!(expected("light.bed", "toggle", &entity("unavailable")), None);
        assert_eq!(expected("cover.door", "toggle", &entity("open")), None);
        assert_eq!(expected("light.bed", "homeassistant.toggle", &entity("off")), None);
        assert_eq!(expected("input_select.mode", "select_next", &entity("off")), None);
        assert_eq!(expected("light.a, light.b", "toggle", &entity("off")), None);
    }

    #[test]
    fn a_lamp_fading_in_shows_on_at_once_and_stays_on() {
        let shared = house("off");
        show(&shared, "light.bed", entity("off"), "on");
        assert_eq!(shown(&shared), "on");
        // Mid-fade, it still reports off: not caught up, so the key stays on.
        reports(&shared, "off");
        assert_eq!(shown(&shared), "on");
        // Then it confirms, and the guess is over.
        reports(&shared, "on");
        assert_eq!(shown(&shared), "on");
        assert!(lock(&shared.ha.guesses).is_empty());
        // Later reports are taken as they come.
        reports(&shared, "off");
        assert_eq!(shown(&shared), "off");
    }

    #[test]
    fn another_state_corrects_the_guess_at_once() {
        let shared = house("off");
        show(&shared, "light.bed", entity("off"), "on");
        reports(&shared, "unavailable");
        assert_eq!(shown(&shared), "unavailable");
        assert!(lock(&shared.ha.guesses).is_empty());
    }

    #[test]
    fn a_refused_call_puts_back_the_real_state() {
        let shared = house("off");
        let number = show(&shared, "light.bed", entity("off"), "on");
        undo(&shared, "light.bed", Some(number));
        assert_eq!(shown(&shared), "off");
    }

    #[test]
    fn with_no_confirmation_it_goes_back_after_a_while() {
        let shared = house("off");
        show(&shared, "light.bed", entity("off"), "on");
        reports(&shared, "off");
        assert_eq!(shown(&shared), "on");
        std::thread::sleep(LONGEST + Duration::from_millis(300));
        assert_eq!(shown(&shared), "off");
        // A report after the deadline is shown as is.
        reports(&shared, "off");
        assert_eq!(shown(&shared), "off");
    }

    #[test]
    fn an_old_timer_leaves_a_newer_guess_alone() {
        let shared = house("off");
        let first = show(&shared, "light.bed", entity("off"), "on");
        let _second = show(&shared, "light.bed", entity("off"), "on");
        undo(&shared, "light.bed", Some(first));
        assert_eq!(shown(&shared), "on");
    }

    #[test]
    fn a_key_press_without_a_connection_guesses_nothing() {
        let (shared, _opened) = Shared::new(crate::model::Config::default(), true);
        lock(&shared.ha.entities).insert("light.bed".into(), entity("off"));
        assert!(crate::ha::call_from_key(&shared, "light.bed", "toggle", "").is_err());
        assert_eq!(shown(&shared), "off");
        assert!(lock(&shared.ha.guesses).is_empty());
    }
}
