use arrayvec::ArrayVec;

use super::{state::PortState, ForwardedTLVProvider, Port, PortActionIterator, Running};
use crate::{
    config::ProtocolVersion, datastructures::{
        common::{PortIdentity, Tlv, TlvSetBuilder, TlvType},
        messages::{DelayReqMessage, Header, Message, MAX_DATA_LEN}, messages_v1,
    }, filters::Filter, port::{actions::TimestampContextInner, MessageV1, PortAction, TimestampContext}, ptp_instance::PtpInstanceStateMutex, time::Time
};

impl<A, C, F: Filter, R, S: PtpInstanceStateMutex> Port<'_, Running, A, R, C, F, S> {
    pub(super) fn send_sync(&mut self) -> PortActionIterator<'_> {
        if matches!(self.port_state, PortState::Master) {
            log::trace!("sending sync message");

            let seq_id = self.sync_seq_ids.generate();
            let serialize_result = self.instance_state.with_ref(|state| {
                match self.config.protocol_version {
                    ProtocolVersion::PTPv2 => {
                        Message::sync(
                            &state.default_ds,
                            self.port_identity,
                            seq_id,
                            self.config.minor_ptp_version.into(),
                        )
                        .serialize(&mut self.packet_buffer)
                    }
                    ProtocolVersion::PTPv1 => MessageV1::sync(
                        state,
                        self.port_identity,
                        seq_id,
                        self.config.sync_interval,
                    )
                    .serialize(&mut self.packet_buffer),
                }
            });
            let packet_length = match serialize_result {
                Ok(message) => message,
                Err(error) => {
                    log::error!("Statime bug: Could not serialize sync: {:?}", error);
                    return actions![];
                }
            };

            actions![
                PortAction::ResetSyncTimer {
                    duration: self.config.sync_interval.as_core_duration(),
                },
                PortAction::SendEvent {
                    context: TimestampContext {
                        inner: TimestampContextInner::Sync { id: seq_id },
                    },
                    data: &self.packet_buffer[..packet_length],
                    link_local: false,
                }
            ]
        } else {
            actions![]
        }
    }

    pub(super) fn handle_sync_timestamp(
        &mut self,
        id: u16,
        timestamp: Time,
    ) -> PortActionIterator<'_> {
        if matches!(self.port_state, PortState::Master) {
            let serialize_result = self.instance_state.with_ref(|state| {
                match self.config.protocol_version {
                    ProtocolVersion::PTPv2 => {
                        Message::follow_up(
                            &state.default_ds,
                            self.port_identity,
                            id,
                            timestamp,
                            self.config.minor_ptp_version.into(),
                        )
                        .serialize(&mut self.packet_buffer)
                    }
                    ProtocolVersion::PTPv1 => {
                        MessageV1::follow_up(&state.default_ds, self.port_identity, id, timestamp)
                            .serialize(&mut self.packet_buffer)
                    }
                }
            });
            let packet_length = match serialize_result {
                Ok(length) => length,
                Err(error) => {
                    log::error!(
                        "Statime bug: Could not serialize sync follow up {:?}",
                        error
                    );
                    return actions![];
                }
            };

            actions![PortAction::SendGeneral {
                data: &self.packet_buffer[..packet_length],
                link_local: false,
            }]
        } else {
            actions![]
        }
    }

    pub(super) fn send_announce(
        &mut self,
        tlv_provider: &mut impl ForwardedTLVProvider,
    ) -> PortActionIterator<'_> {
        // PTPv1 does not have separate announce, master metadata is carried in Sync message
        if matches!(self.port_state, PortState::Master) && matches!(self.config.protocol_version, ProtocolVersion::PTPv2) {
            log::trace!("sending announce message");

            let mut tlv_buffer = [0; MAX_DATA_LEN];
            let mut tlv_builder = TlvSetBuilder::new(&mut tlv_buffer);

            let mut message = self.instance_state.with_ref(|state| {
                Message::announce(
                    state,
                    self.port_identity,
                    self.announce_seq_ids.generate(),
                    self.config.minor_ptp_version.into(),
                )
            });
            let mut tlv_margin = MAX_DATA_LEN - message.wire_size();

            let path_trace_enabled = self.instance_state.with_ref(|state| {
                let default_ds = &state.default_ds;
                let path_trace_ds = &state.path_trace_ds;
                if path_trace_ds.enable {
                    'path_trace: {
                        let mut path = path_trace_ds.list.clone();
                        if path.try_push(default_ds.clock_identity).is_err() {
                            break 'path_trace;
                        }

                        let value: ArrayVec<u8, MAX_DATA_LEN> =
                            path.into_iter().flat_map(|ci| ci.0).collect();
                        let tlv = Tlv {
                            tlv_type: TlvType::PathTrace,
                            value: value.as_slice().into(),
                        };

                        let tlv_size = tlv.wire_size();
                        if tlv_margin > tlv_size {
                            tlv_margin -= tlv_size;
                            // Will not fail as previous checks ensure sufficient space in buffer.
                            tlv_builder.add(tlv).unwrap();
                        }
                    }
                }

                path_trace_ds.enable
            });

            while let Some(tlv) = tlv_provider.next_if_smaller(tlv_margin) {
                assert!(tlv.size() < tlv_margin);
                let parent_port_identity = self
                    .instance_state
                    .with_ref(|s| s.parent_ds.parent_port_identity);
                if parent_port_identity != tlv.sender_identity {
                    // Ignore, shouldn't be forwarded
                    continue;
                }

                // Don't forward PATH_TRACE TLVs, we processed them and added our own
                if path_trace_enabled && tlv.tlv.tlv_type == TlvType::PathTrace {
                    continue;
                }

                tlv_margin -= tlv.size();
                // Will not fail as previous checks ensure sufficient space in buffer.
                tlv_builder.add(tlv.tlv).unwrap();
            }

            message.suffix = tlv_builder.build();

            let packet_length = match message.serialize(&mut self.packet_buffer) {
                Ok(length) => length,
                Err(error) => {
                    log::error!(
                        "Statime bug: Could not serialize announce message {:?}",
                        error
                    );
                    return actions![];
                }
            };

            actions![
                PortAction::ResetAnnounceTimer {
                    duration: self.config.announce_interval.as_core_duration(),
                },
                PortAction::SendGeneral {
                    data: &self.packet_buffer[..packet_length],
                    link_local: false,
                }
            ]
        } else {
            actions![]
        }
    }

    pub(super) fn handle_delay_req(
        &mut self,
        header: Header,
        message: DelayReqMessage,
        timestamp: Time,
    ) -> PortActionIterator<'_> {
        if matches!(self.port_state, PortState::Master) {
            log::debug!("Received DelayReq");
            let delay_resp_message = Message::delay_resp(
                header,
                message,
                self.port_identity,
                self.config.min_delay_req_interval(),
                timestamp,
            );

            let packet_length = match delay_resp_message.serialize(&mut self.packet_buffer) {
                Ok(length) => length,
                Err(error) => {
                    log::error!("Could not serialize delay response: {:?}", error);
                    return actions![];
                }
            };

            actions![PortAction::SendGeneral {
                data: &self.packet_buffer[..packet_length],
                link_local: false,
            }]
        } else {
            actions![]
        }
    }

    pub(super) fn handle_delay_req_v1(
        &mut self,
        header: messages_v1::Header,
        timestamp: Time,
    ) -> PortActionIterator {
        // We only serve the default subdomain, don't confuse slaves in others
        if matches!(self.port_state, PortState::Master)
            && header.subdomain == messages_v1::Header::default().subdomain
        {
            log::debug!("Received DelayReq v1");
            let delay_resp_message = self.instance_state.with_ref(|state| {
                MessageV1::delay_resp(&state.default_ds, self.port_identity, &header, timestamp)
            });

            let packet_length = match delay_resp_message.serialize(&mut self.packet_buffer) {
                Ok(length) => length,
                Err(error) => {
                    log::error!("Could not serialize delay response v1: {:?}", error);
                    return actions![];
                }
            };

            actions![PortAction::SendGeneral {
                data: &self.packet_buffer[..packet_length],
                link_local: false,
            }]
        } else {
            actions![]
        }
    }

    pub(super) fn handle_pdelay_req(
        &mut self,
        header: Header,
        timestamp: Time,
    ) -> PortActionIterator<'_> {
        log::debug!("Received PDelayReq");
        let pdelay_resp_message = self.instance_state.with_ref(|state| {
            Message::pdelay_resp(
                &state.default_ds,
                self.port_identity,
                header,
                timestamp,
                self.config.minor_ptp_version.into(),
            )
        });

        let packet_length = match pdelay_resp_message.serialize(&mut self.packet_buffer) {
            Ok(length) => length,
            Err(error) => {
                log::error!("Could not serialize pdelay response: {:?}", error);
                return actions![];
            }
        };

        actions![PortAction::SendEvent {
            data: &self.packet_buffer[..packet_length],
            context: TimestampContext {
                inner: TimestampContextInner::PDelayResp {
                    id: header.sequence_id,
                    requestor_identity: header.source_port_identity
                }
            },
            link_local: true,
        }]
    }

    pub(super) fn handle_pdelay_response_timestamp(
        &mut self,
        id: u16,
        requestor_identity: PortIdentity,
        timestamp: Time,
    ) -> PortActionIterator<'_> {
        let pdelay_resp_follow_up_messgae = self.instance_state.with_ref(|state| {
            Message::pdelay_resp_follow_up(
                &state.default_ds,
                self.port_identity,
                requestor_identity,
                id,
                timestamp,
                self.config.minor_ptp_version.into(),
            )
        });

        let packet_length = match pdelay_resp_follow_up_messgae.serialize(&mut self.packet_buffer) {
            Ok(length) => length,
            Err(error) => {
                log::error!("Could not serialize pdelay_response_followup: {:?}", error);
                return actions![];
            }
        };

        actions![PortAction::SendGeneral {
            data: &self.packet_buffer[..packet_length],
            link_local: true,
        }]
    }
}

#[cfg(test)]
mod tests {
    use fixed::types::{I48F16, U96F32};

    use super::*;
    use crate::{
        bmc::bmca::Bmca,
        config::{ClockIdentity, DelayMechanism},
        datastructures::{
            common::{PortIdentity, TimeInterval},
            datasets::PathTraceDS,
            messages::{Header, MessageBody},
        },
        port::{
            state::DelayState,
            tests::{setup_test_port, setup_test_port_custom_identity, setup_test_state},
            NoForwardedTLVs,
        },
        time::{Duration, Interval},
    };

    #[test]
    fn test_delay_response() {
        let state = setup_test_state();

        let mut port = setup_test_port(&state);

        port.set_forced_port_state(PortState::Master);

        port.config.delay_mechanism = DelayMechanism::E2E {
            interval: Interval::from_log_2(2),
        };

        let mut action = port.handle_delay_req(
            Header {
                sequence_id: 5123,
                source_port_identity: PortIdentity {
                    port_number: 83,
                    ..Default::default()
                },
                correction_field: TimeInterval(I48F16::from_bits(400)),
                ..Header::new(1)
            },
            DelayReqMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_fixed_nanos(U96F32::from_bits((200000 << 32) + (500 << 16))),
        );

        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = action.next()
        else {
            panic!("Unexpected resulting action");
        };
        assert!(action.next().is_none());
        drop(action);

        let msg = Message::deserialize(data).unwrap();
        let msg_header = msg.header;

        let msg = match msg.body {
            MessageBody::DelayResp(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(
            msg.requesting_port_identity,
            PortIdentity {
                port_number: 83,
                ..Default::default()
            }
        );
        assert_eq!(msg_header.sequence_id, 5123);
        assert_eq!(msg.receive_timestamp, Time::from_micros(200).into());
        assert_eq!(msg_header.log_message_interval, 2);
        assert_eq!(
            msg_header.correction_field,
            TimeInterval(I48F16::from_bits(900))
        );

        port.config.delay_mechanism = DelayMechanism::E2E {
            interval: Interval::from_log_2(5),
        };

        let mut action = port.handle_delay_req(
            Header {
                sequence_id: 879,
                source_port_identity: PortIdentity {
                    port_number: 12,
                    ..Default::default()
                },
                correction_field: TimeInterval(I48F16::from_bits(200)),
                ..Header::new(1)
            },
            DelayReqMessage {
                origin_timestamp: Time::from_micros(0).into(),
            },
            Time::from_fixed_nanos(U96F32::from_bits((220000 << 32) + (300 << 16))),
        );

        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = action.next()
        else {
            panic!("Unexpected resulting action");
        };
        assert!(action.next().is_none());

        let msg = Message::deserialize(data).unwrap();
        let msg_header = msg.header;

        let msg = match msg.body {
            MessageBody::DelayResp(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(
            msg.requesting_port_identity,
            PortIdentity {
                port_number: 12,
                ..Default::default()
            }
        );
        assert_eq!(msg_header.sequence_id, 879);
        assert_eq!(msg.receive_timestamp, Time::from_micros(220).into());
        assert_eq!(msg_header.log_message_interval, 5);
        assert_eq!(
            msg_header.correction_field,
            TimeInterval(I48F16::from_bits(500))
        );
    }

    /// Drives a PTPv1 master and slave against each other over the wire format
    #[test]
    fn test_v1_master_with_slave() {
        let master_id = ClockIdentity::from_mac_address([2, 0, 0, 0, 0, 1]);
        let slave_id = ClockIdentity::from_mac_address([2, 0, 0, 0, 0, 2]);

        let master_state = setup_test_state();
        master_state.borrow_mut().default_ds.clock_identity = master_id;
        master_state.borrow_mut().default_ds.priority_1 = 100;
        master_state
            .borrow_mut()
            .parent_ds
            .parent_port_identity
            .clock_identity = master_id;
        let slave_state = setup_test_state();
        slave_state.borrow_mut().default_ds.clock_identity = slave_id;

        let port_identity = |clock_identity| PortIdentity {
            clock_identity,
            port_number: 1,
        };
        let mut master = setup_test_port_custom_identity(&master_state, port_identity(master_id));
        let mut slave = setup_test_port_custom_identity(&slave_state, port_identity(slave_id));
        master.config.protocol_version = ProtocolVersion::PTPv1;
        slave.config.protocol_version = ProtocolVersion::PTPv1;

        master_state.borrow_mut().default_ds.number_ports = 1;
        slave_state.borrow_mut().default_ds.number_ports = 1;
        master.set_forced_port_state(PortState::Master);
        // There is no separate announce message in PTPv1
        assert!(master
            .handle_announce_timer(&mut NoForwardedTLVs)
            .next()
            .is_none());

        // Enough syncs to qualify as a foreign master
        for _ in 0..3 {
            let mut actions = master.handle_sync_timer();
            let Some(PortAction::ResetSyncTimer { .. }) = actions.next() else {
                panic!("Unexpected action");
            };
            let Some(PortAction::SendEvent {
                data,
                link_local: false,
                ..
            }) = actions.next()
            else {
                panic!("Unexpected action");
            };
            assert_eq!(data.len(), 124);
            assert_eq!(data[32], 0);
            assert_eq!(data[35], 1 << 3);
            drop(slave.handle_event_receive(data, Time::from_micros(1)));
        }

        let mut slave = slave.start_bmca();
        slave.calculate_best_local_announce_message();
        let recommended = Bmca::<()>::calculate_recommended_state(
            &slave_state.borrow().default_ds,
            slave.best_local_announce_message_for_bmca(),
            slave.best_local_announce_message_for_state(),
            slave.state(),
        )
        .unwrap();
        {
            let state = &mut *slave_state.borrow_mut();
            slave.set_recommended_state(
                recommended,
                &mut state.path_trace_ds,
                &mut state.time_properties_ds,
                &mut state.current_ds,
                &mut state.parent_ds,
                &state.default_ds,
            );
            assert_eq!(
                state.parent_ds.parent_port_identity,
                port_identity(master_id)
            );
            assert_eq!(state.parent_ds.grandmaster_identity, master_id);
            assert_eq!(state.parent_ds.grandmaster_priority_1, 64);
            assert_eq!(
                state.parent_ds.grandmaster_clock_quality,
                Default::default()
            );
            assert_eq!(state.current_ds.steps_removed, 1);
        }
        let (mut slave, _) = slave.end_bmca();
        assert!(slave.is_steering());

        // Sync sent at 100, received at 110
        let mut actions = master.handle_sync_timer();
        actions.next();
        let Some(PortAction::SendEvent { data, context, .. }) = actions.next() else {
            panic!("Unexpected action");
        };
        drop(slave.handle_event_receive(data, Time::from_micros(110)));
        drop(actions);
        let mut actions = master.handle_send_timestamp(context, Time::from_micros(100));
        let Some(PortAction::SendGeneral { data, .. }) = actions.next() else {
            panic!("Unexpected action");
        };
        assert_eq!(data.len(), 52);
        assert_eq!(data[30..32], data[42..44]);
        assert_eq!(data[44..52], [0, 0, 0, 0, 0, 1, 0x86, 0xa0]);
        drop(slave.handle_general_receive(data));
        drop(actions);

        let PortState::Slave(ref state) = slave.port_state else {
            panic!("Not a slave");
        };
        assert_eq!(state.last_raw_sync_offset, Some(Duration::from_micros(10)));

        // DelayReq sent at 200, received at 220
        let mut actions = slave.handle_delay_request_timer();
        actions.next();
        let Some(PortAction::SendEvent { data, context, .. }) = actions.next() else {
            panic!("Unexpected action");
        };
        let mut request = [0; MAX_DATA_LEN];
        let length = data.len();
        request[..length].copy_from_slice(data);
        drop(actions);
        drop(slave.handle_send_timestamp(context, Time::from_micros(200)));

        let mut actions =
            master.handle_event_receive(&request[..length], Time::from_micros(220));
        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert_eq!(data.len(), 60);
        assert_eq!(data[50..56], slave_id.0[..6]);
        drop(slave.handle_general_receive(data));
        drop(actions);

        // A complete measurement leaves no delay measurement in progress
        let PortState::Slave(ref state) = slave.port_state else {
            panic!("Not a slave");
        };
        assert_eq!(state.delay_state, DelayState::Empty);

        // The largest possible distance from the grandmaster does not overflow
        let mut actions = master.handle_sync_timer();
        actions.next();
        let Some(PortAction::SendEvent { data, .. }) = actions.next() else {
            panic!("Unexpected action");
        };
        let mut sync = [0; MAX_DATA_LEN];
        let length = data.len();
        sync[..length].copy_from_slice(data);
        drop(actions);
        sync[90..92].copy_from_slice(&u16::MAX.to_be_bytes());
        drop(slave.handle_event_receive(&sync[..length], Time::from_micros(300)));
        assert_eq!(slave_state.borrow().current_ds.steps_removed, u16::MAX);

        // Requests from other subdomains are not ours to answer
        request[4..20].copy_from_slice(b"_ALT1\0\0\0\0\0\0\0\0\0\0\0");
        assert!(master
            .handle_event_receive(&request[..length], Time::from_micros(220))
            .next()
            .is_none());

        // Only a master answers
        master.set_forced_port_state(PortState::Listening);
        assert!(master.handle_sync_timer().next().is_none());
    }

    #[test]
    fn test_v1_sync_as_boundary_clock() {
        let state = setup_test_state();
        let mut port = setup_test_port(&state);
        port.config.protocol_version = ProtocolVersion::PTPv1;
        port.set_forced_port_state(PortState::Master);

        // Grandmaster acquired via PTPv2 on another port
        {
            let mut state = state.borrow_mut();
            state.default_ds.number_ports = 2;
            state.current_ds.steps_removed = 1;
            state.parent_ds.parent_port_identity.clock_identity =
                ClockIdentity([1, 2, 3, 0xff, 0xfe, 4, 5, 6]);
            state.parent_ds.grandmaster_identity = ClockIdentity([1, 2, 3, 0xff, 0xfe, 4, 5, 6]);
            state.parent_ds.grandmaster_v1 = None;
        }

        let mut actions = port.send_sync();
        actions.next();
        let Some(PortAction::SendEvent { data, .. }) = actions.next() else {
            panic!("Unexpected action");
        };
        let messages_v1::MessageBody::Sync(sync) = MessageV1::deserialize(data).unwrap().body
        else {
            panic!("Unexpected message type");
        };
        assert!(sync.header.ptp_boundary_clock);
        assert_eq!(sync.grandmaster.clock_uuid, [1, 2, 3, 4, 5, 6]);
        assert_eq!(sync.parent_uuid, [1, 2, 3, 4, 5, 6]);
        assert_eq!(sync.local_steps_removed, 1);
    }

    #[test]
    fn test_announce() {
        let state = setup_test_state();

        let mut state_ref = state.borrow_mut();
        state_ref.default_ds.priority_1 = 15;
        state_ref.default_ds.priority_2 = 128;
        state_ref.parent_ds.grandmaster_priority_1 = 15;
        state_ref.parent_ds.grandmaster_priority_2 = 128;

        drop(state_ref);

        let mut port = setup_test_port(&state);

        port.set_forced_port_state(PortState::Master);

        let mut actions = port.send_announce(&mut NoForwardedTLVs);

        assert!(matches!(
            actions.next(),
            Some(PortAction::ResetAnnounceTimer { .. })
        ));
        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());
        drop(actions);

        let msg = Message::deserialize(data).unwrap();
        let msg_header = msg.header;

        let msg_body = match msg.body {
            MessageBody::Announce(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(msg_body.grandmaster_priority_1, 15);
        assert_eq!(msg.suffix, Default::default());

        let mut actions = port.send_announce(&mut NoForwardedTLVs);

        assert!(matches!(
            actions.next(),
            Some(PortAction::ResetAnnounceTimer { .. })
        ));
        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());

        let msg2 = Message::deserialize(data).unwrap();
        let msg2_header = msg2.header;

        let msg2_body = match msg2.body {
            MessageBody::Announce(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(msg2_body.grandmaster_priority_1, 15);
        assert_eq!(msg2.suffix, Default::default());
        assert_ne!(msg2_header.sequence_id, msg_header.sequence_id);
    }

    #[test]
    fn test_announce_path_trace() {
        let state = setup_test_state();

        let mut state_ref = state.borrow_mut();
        state_ref.default_ds.priority_1 = 15;
        state_ref.default_ds.priority_2 = 128;
        state_ref.parent_ds.grandmaster_priority_1 = 15;
        state_ref.parent_ds.grandmaster_priority_2 = 128;
        state_ref.path_trace_ds = PathTraceDS::new(true);

        drop(state_ref);

        let mut port = setup_test_port(&state);

        port.set_forced_port_state(PortState::Master);

        let mut actions = port.send_announce(&mut NoForwardedTLVs);

        assert!(matches!(
            actions.next(),
            Some(PortAction::ResetAnnounceTimer { .. })
        ));
        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());
        drop(actions);

        let msg = Message::deserialize(data).unwrap();

        let msg_body = match msg.body {
            MessageBody::Announce(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(msg_body.grandmaster_priority_1, 15);

        let mut tlvs = msg.suffix.tlv();
        let Some(Tlv {
            tlv_type: TlvType::PathTrace,
            value,
        }) = tlvs.next()
        else {
            panic!("Unexpected or missing TLV")
        };
        assert_eq!(value.as_ref(), [0; 8].as_ref());
        assert!(tlvs.next().is_none());
    }

    #[test]
    fn test_sync() {
        let state = setup_test_state();

        let mut state_ref = state.borrow_mut();
        state_ref.default_ds.priority_1 = 15;
        state_ref.default_ds.priority_2 = 128;
        state_ref.parent_ds.grandmaster_priority_1 = 15;
        state_ref.parent_ds.grandmaster_priority_2 = 128;

        drop(state_ref);

        let mut port = setup_test_port(&state);

        port.set_forced_port_state(PortState::Master);
        let mut actions = port.send_sync();

        assert!(matches!(
            actions.next(),
            Some(PortAction::ResetSyncTimer { .. })
        ));
        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());
        drop(actions);

        let sync = Message::deserialize(data).unwrap();
        let sync_header = sync.header;

        let _sync = match sync.body {
            MessageBody::Sync(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        let id = match context.inner {
            TimestampContextInner::Sync { id } => id,
            _ => panic!("Wrong type of context"),
        };

        let mut actions = port.handle_sync_timestamp(
            id,
            Time::from_fixed_nanos(U96F32::from_bits((601300 << 32) + (230 << 16))),
        );

        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());
        drop(actions);

        let follow = Message::deserialize(data).unwrap();
        let follow_header = follow.header;

        let follow = match follow.body {
            MessageBody::FollowUp(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_eq!(sync_header.sequence_id, follow_header.sequence_id);
        assert_eq!(
            sync_header.correction_field,
            TimeInterval(I48F16::from_bits(0))
        );
        assert_eq!(
            follow.precise_origin_timestamp,
            Time::from_fixed_nanos(601300).into()
        );
        assert_eq!(
            follow_header.correction_field,
            TimeInterval(I48F16::from_bits(230))
        );

        let mut actions = port.send_sync();

        assert!(matches!(
            actions.next(),
            Some(PortAction::ResetSyncTimer { .. })
        ));
        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());
        drop(actions);

        let sync2 = Message::deserialize(data).unwrap();
        let sync2_header = sync2.header;

        let _sync2 = match sync2.body {
            MessageBody::Sync(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        let id = match context.inner {
            TimestampContextInner::Sync { id } => id,
            _ => panic!("wrong type of context"),
        };

        let mut actions = port.handle_sync_timestamp(
            id,
            Time::from_fixed_nanos(U96F32::from_bits((1000601300 << 32) + (543 << 16))),
        );

        let Some(PortAction::SendGeneral {
            data,
            link_local: false,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };
        assert!(actions.next().is_none());

        let follow2 = Message::deserialize(data).unwrap();
        let follow2_header = follow2.header;

        let follow2 = match follow2.body {
            MessageBody::FollowUp(msg) => msg,
            _ => panic!("Unexpected message type"),
        };

        assert_ne!(sync_header.sequence_id, sync2_header.sequence_id);
        assert_eq!(sync2_header.sequence_id, follow2_header.sequence_id);
        assert_eq!(
            sync2_header.correction_field,
            TimeInterval(I48F16::from_bits(0))
        );
        assert_eq!(
            follow2.precise_origin_timestamp,
            Time::from_fixed_nanos(1000601300).into()
        );
        assert_eq!(
            follow2_header.correction_field,
            TimeInterval(I48F16::from_bits(543))
        );
    }

    #[test]
    fn test_peer_delay() {
        let state = setup_test_state();

        let mut port = setup_test_port(&state);

        let mut actions = port.handle_pdelay_req(Header::new(1), Time::from_micros(500));

        let Some(PortAction::SendEvent {
            context,
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };

        let response = Message::deserialize(data).unwrap();
        let MessageBody::PDelayResp(response_body) = response.body else {
            panic!("Unexpected message sent by port");
        };
        assert_eq!(
            response_body.request_receive_timestamp,
            Time::from_micros(500).into()
        );
        assert!(actions.next().is_none());
        drop(actions);

        let mut actions = port.handle_send_timestamp(context, Time::from_micros(550));

        let Some(PortAction::SendGeneral {
            data,
            link_local: true,
        }) = actions.next()
        else {
            panic!("Unexpected action");
        };

        let response = Message::deserialize(data).unwrap();
        let MessageBody::PDelayRespFollowUp(response_body) = response.body else {
            panic!("Unexpected message sent by port");
        };
        assert_eq!(
            response_body.response_origin_timestamp,
            Time::from_micros(550).into()
        );
        assert!(actions.next().is_none());
        drop(actions);
    }
}
