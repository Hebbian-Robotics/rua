use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use hebbian_contracts::{Event, Frame, ServerMessage};
use serde::Serialize;
use tokio::sync::{broadcast, watch};

const RETAINED_EVENTS: usize = 4096;
const RETAINED_CONTROL_GROUP_LOG_FRAMES: usize = 4096;

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum StreamPayload {
    Message(ServerMessage),
    Notice(StreamNotice),
}

impl StreamPayload {
    pub(super) fn is_server_state(&self) -> bool {
        matches!(self, Self::Message(ServerMessage::State { .. }))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamNotice {
    ResyncRequired {
        #[serde(skip_serializing_if = "Option::is_none")]
        control_group: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'static str>,
    },
}

#[derive(Debug, Clone)]
pub struct ServerEvent {
    pub sequence: u64,
    pub payload: Arc<StreamPayload>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum SnapshotKey {
    ControlGroupState(String),
    ControlGroupSnapshot(String),
    RobotState,
    Job(Vec<String>),
}

struct JournalState {
    next_sequence: u64,
    events: VecDeque<ServerEvent>,
    snapshots: BTreeMap<SnapshotKey, ServerEvent>,
    records: VecDeque<((String, hebbian_contracts::CommandId), ServerEvent)>,
}

// INVARIANT: Events and subscription are captured under one lock to avoid replay gaps.
pub(crate) struct EventJournal {
    state: Mutex<JournalState>,
    updates: broadcast::Sender<ServerEvent>,
    server_state: watch::Sender<Option<ServerEvent>>,
}

// CONSTRAINT: A cursor outside retained history requires a new snapshot.
pub enum EventSubscription {
    Replay {
        events: Vec<ServerEvent>,
        updates: broadcast::Receiver<ServerEvent>,
    },
    ResyncRequired,
}

impl Default for EventJournal {
    fn default() -> Self {
        let (updates, _) = broadcast::channel(RETAINED_EVENTS);
        Self {
            state: Mutex::new(JournalState {
                next_sequence: 1,
                events: VecDeque::new(),
                snapshots: BTreeMap::new(),
                records: VecDeque::new(),
            }),
            updates,
            server_state: watch::channel(None).0,
        }
    }
}

impl EventJournal {
    pub fn publish(&self, message: ServerMessage) {
        self.publish_payload(StreamPayload::Message(message));
    }

    pub fn resync_control_group(&self, control_group: String) {
        self.publish_payload(StreamPayload::Notice(StreamNotice::ResyncRequired {
            control_group: Some(control_group),
            detail: None,
        }));
    }

    fn publish_payload(&self, payload: StreamPayload) {
        let is_state = payload.is_server_state();
        let mut journal = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let event = journal.publish(payload, &self.updates);
        if is_state {
            self.server_state.send_replace(Some(event));
        }
    }

    pub async fn state_reflecting(
        &self,
        records: &[hebbian_contracts::ControlGroupRecord],
    ) -> Option<u64> {
        let mut states = self.server_state.subscribe();
        // WHY: Controller loss can finish a record without a follow-up sample.
        // Use a later state reporting unavailable feedback in that case.
        let previously_published = states.borrow().as_ref().map(|event| event.sequence);
        let event = states
            .wait_for(|event| {
                let Some(event) = event else { return false };
                let StreamPayload::Message(ServerMessage::State { state }) = event.payload.as_ref()
                else {
                    return false;
                };
                records.iter().all(|record| {
                    state.control_groups.iter().any(|control_group| {
                        control_group.control_group == record.control_group
                            && control_group
                                .active_command
                                .as_ref()
                                .is_none_or(|active| active.command_id != record.record.command_id)
                            && ((control_group.sampled_unix_nano.is_none()
                                && Some(event.sequence) > previously_published)
                                || control_group.last_command.as_ref().is_some_and(|last| {
                                    last.command_id == record.record.command_id
                                        || last.finished_unix_nano()
                                            >= record.record.finished_unix_nano()
                                }))
                    })
                })
            })
            .await
            .ok()?;
        event.as_ref().map(|event| event.sequence)
    }

    pub fn invalidate_server_state(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.snapshots.remove(&SnapshotKey::RobotState).is_some() {
            self.server_state.send_replace(None);
            state.publish(
                StreamPayload::Notice(StreamNotice::ResyncRequired {
                    control_group: None,
                    detail: Some("Server state is unavailable"),
                }),
                &self.updates,
            );
        }
    }

    // INVARIANT: Capture the latest retained state and start live delivery atomically.
    pub fn subscribe_with_snapshot(
        &self,
    ) -> (
        u64,
        Vec<Arc<StreamPayload>>,
        broadcast::Receiver<ServerEvent>,
    ) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshots = state
            .snapshots
            .values()
            .chain(state.records.iter().map(|(_, event)| event))
            .collect::<Vec<_>>();
        snapshots.sort_unstable_by_key(|event| event.sequence);
        (
            state.next_sequence - 1,
            snapshots
                .into_iter()
                .map(|event| Arc::clone(&event.payload))
                .collect(),
            self.updates.subscribe(),
        )
    }

    pub fn subscribe_after(&self, cursor: u64) -> EventSubscription {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let newest = state.next_sequence - 1;
        let oldest = state
            .events
            .front()
            .map_or(state.next_sequence, |event| event.sequence);
        if cursor > newest || cursor.saturating_add(1) < oldest {
            return EventSubscription::ResyncRequired;
        }
        let updates = self.updates.subscribe();
        let events = state
            .events
            .iter()
            .filter(|event| event.sequence > cursor)
            .cloned()
            .collect();
        EventSubscription::Replay { events, updates }
    }
}

impl JournalState {
    #[expect(
        clippy::expect_used,
        reason = "A u64 event counter cannot exhaust in practice; wrapping would make replay cursors ambiguous."
    )]
    fn publish(
        &mut self,
        payload: StreamPayload,
        updates: &broadcast::Sender<ServerEvent>,
    ) -> ServerEvent {
        let event = ServerEvent {
            sequence: self.next_sequence,
            payload: Arc::new(payload),
        };
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .expect("server event sequence exhausted");
        if let StreamPayload::Message(message) = event.payload.as_ref() {
            let key = match message {
                ServerMessage::Frame {
                    control_group,
                    frame,
                } => self.retain_control_group_frame(control_group, frame, &event),
                ServerMessage::State { .. } => Some(SnapshotKey::RobotState),
                ServerMessage::JobRunState {
                    job_run: Some(record),
                } => Some(SnapshotKey::Job(record.control_groups.clone())),
                ServerMessage::JobRunState { .. }
                | ServerMessage::Run { .. }
                | ServerMessage::RunEvent { .. }
                | ServerMessage::RunSpan { .. }
                | ServerMessage::RunResync { .. } => None,
            };
            if let Some(key) = key {
                self.snapshots.insert(key, event.clone());
            }
        }
        self.events.push_back(event.clone());
        if self.events.len() > RETAINED_EVENTS {
            self.events.pop_front();
        }
        let _ = updates.send(event.clone());
        event
    }

    fn retain_control_group_frame(
        &mut self,
        control_group: &str,
        frame: &Frame,
        event: &ServerEvent,
    ) -> Option<SnapshotKey> {
        match &frame.event {
            Event::State(_) => {
                return Some(SnapshotKey::ControlGroupState(control_group.to_owned()));
            }
            Event::Snapshot { .. } => {
                self.records
                    .retain(|((record_control_group, _), _)| record_control_group != control_group);
                return Some(SnapshotKey::ControlGroupSnapshot(control_group.to_owned()));
            }
            Event::Record(record) => {
                self.records.retain(|((record_control_group, command), _)| {
                    record_control_group != control_group || command != &record.command_id
                });
                self.records.push_back((
                    (control_group.to_owned(), record.command_id.clone()),
                    event.clone(),
                ));
                if self.records.len() > RETAINED_EVENTS {
                    self.records.pop_front();
                }
            }
            Event::Resync { .. }
            | Event::Mode { .. }
            | Event::Rejected { .. }
            | Event::Tripped { .. }
            | Event::ControllerUnavailable { .. }
            | Event::ControllerAvailable => {}
        }
        self.refresh_control_group_snapshot(control_group, frame);
        None
    }

    // WHY: Refresh the retained snapshot from the sequenced log so later clients see controller recovery.
    fn refresh_control_group_snapshot(&mut self, control_group: &str, frame: &Frame) {
        let Some(frame_sequence) = frame.seq else {
            return;
        };
        let Some(snapshot) = self
            .snapshots
            .get_mut(&SnapshotKey::ControlGroupSnapshot(control_group.to_owned()))
        else {
            return;
        };
        let StreamPayload::Message(ServerMessage::Frame {
            frame: snapshot, ..
        }) = Arc::make_mut(&mut snapshot.payload)
        else {
            return;
        };
        let Event::Snapshot {
            seq,
            mode,
            fault,
            log,
            ..
        } = &mut snapshot.event
        else {
            return;
        };
        if let Event::Mode {
            mode: new_mode,
            fault: new_fault,
        } = &frame.event
        {
            *mode = *new_mode;
            fault.clone_from(new_fault);
        }
        log.push(frame.clone());
        if log.len() > RETAINED_CONTROL_GROUP_LOG_FRAMES {
            log.remove(0);
        }
        *seq = frame_sequence;
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, EventJournal, EventSubscription, Frame, RETAINED_EVENTS, ServerMessage};
    use hebbian_contracts::{CommandRecord, ControlGroupMode, Sample};

    fn frame(journal: &EventJournal, control_group: &str, seq: Option<u64>, event: Event) {
        journal.publish(ServerMessage::Frame {
            control_group: control_group.to_owned(),
            frame: Box::new(Frame::emitted_now(seq, event)),
        });
    }

    fn snapshot(seq: u64, mode: ControlGroupMode, fault: Option<String>, log: Vec<Frame>) -> Event {
        Event::Snapshot {
            seq,
            mode,
            fault,
            log,
            sample: None,
            records: vec![],
        }
    }

    fn record(command_id: &str) -> Event {
        Event::Record(CommandRecord::new(
            command_id.into(),
            "stop",
            hebbian_contracts::UnixNanos(0),
            hebbian_contracts::RecordedCommand::Control {
                action: hebbian_contracts::ControlAction::Stop,
            },
        ))
    }

    fn snapshot_items(journal: &EventJournal) -> (u64, Vec<serde_json::Value>) {
        let (cursor, items, _) = journal.subscribe_with_snapshot();
        (
            cursor,
            items
                .iter()
                .map(|item| serde_json::to_value(item.as_ref()).unwrap())
                .collect(),
        )
    }
    #[test]
    fn snapshot_orders_retained_state_and_discards_records_replaced_by_arm_snapshot() {
        let journal = EventJournal::default();
        frame(&journal, "left", None, record("old"));
        frame(
            &journal,
            "left",
            None,
            snapshot(0, ControlGroupMode::Disabled, None, vec![]),
        );
        frame(&journal, "left", None, Event::State(Sample::blank()));
        frame(&journal, "left", None, record("new"));
        let (cursor, snapshot) = snapshot_items(&journal);
        assert_eq!(cursor, 4);
        assert_eq!(snapshot.len(), 3);
        assert_eq!(snapshot[0]["frame"]["event"]["kind"], "snapshot");
        assert_eq!(snapshot[1]["frame"]["event"]["kind"], "state");
        assert_eq!(snapshot[2]["frame"]["event"]["command_id"], "new");
    }

    #[test]
    fn a_later_logged_event_reaches_clients_that_join_after_it() {
        let journal = EventJournal::default();
        frame(
            &journal,
            "left",
            None,
            snapshot(
                1,
                ControlGroupMode::Disabled,
                None,
                vec![Frame::emitted_now(
                    Some(1),
                    Event::ControllerUnavailable {
                        reason: "lost".into(),
                    },
                )],
            ),
        );
        frame(&journal, "left", Some(2), Event::ControllerAvailable);
        frame(&journal, "left", None, Event::State(Sample::blank()));

        let (_, snapshot) = snapshot_items(&journal);
        let control_group_snapshot = &snapshot[0]["frame"]["event"];
        assert_eq!(control_group_snapshot["seq"], 2);
        let log = control_group_snapshot["log"].as_array().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[1]["event"]["kind"], "controller_available");
    }

    #[test]
    fn a_later_mode_change_replaces_the_snapshots_mode_and_clears_its_fault() {
        let journal = EventJournal::default();
        frame(
            &journal,
            "left",
            None,
            snapshot(
                1,
                ControlGroupMode::Faulted,
                Some("stale".to_owned()),
                vec![],
            ),
        );
        frame(
            &journal,
            "left",
            Some(2),
            Event::Mode {
                mode: ControlGroupMode::Disabled,
                fault: None,
            },
        );

        let (_, snapshot) = snapshot_items(&journal);
        let control_group_snapshot = &snapshot[0]["frame"]["event"];
        assert_eq!(control_group_snapshot["mode"], "disabled");
        assert!(control_group_snapshot["fault"].is_null());
    }

    #[test]
    fn snapshot_preserves_records_for_other_control_groups_with_shared_name_prefixes() {
        let journal = EventJournal::default();
        frame(&journal, "left:tool", None, record("move"));
        frame(&journal, "left", None, record("tool:move"));
        frame(
            &journal,
            "left",
            None,
            snapshot(0, ControlGroupMode::Disabled, None, vec![]),
        );

        let (_, snapshot) = snapshot_items(&journal);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0]["control_group"], "left:tool");
        assert_eq!(snapshot[0]["frame"]["event"]["command_id"], "move");
        assert_eq!(snapshot[1]["control_group"], "left");
        assert_eq!(snapshot[1]["frame"]["event"]["kind"], "snapshot");
    }

    #[test]
    fn replay_and_live_delivery_have_no_gap_and_old_cursors_require_resync() {
        let journal = EventJournal::default();
        journal.resync_control_group("left".to_owned());
        let EventSubscription::Replay {
            events,
            mut updates,
        } = journal.subscribe_after(0)
        else {
            panic!("retained cursor must replay");
        };
        journal.resync_control_group("left".to_owned());
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(updates.try_recv().unwrap().sequence, 2);
        for _ in 0..RETAINED_EVENTS {
            journal.resync_control_group("left".to_owned());
        }
        assert!(matches!(
            journal.subscribe_after(0),
            EventSubscription::ResyncRequired
        ));
        assert!(matches!(
            journal.subscribe_after(u64::MAX),
            EventSubscription::ResyncRequired
        ));
    }
}
