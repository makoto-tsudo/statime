use super::{ClockAccuracy, ClockIdentity, ClockQuality};
use crate::datastructures::{WireFormat, WireFormatError};

// TODO make them configurable instead of constants
pub(crate) const V2_COMPAT_PRIORITY1: u8 = 128;
pub(crate) const V2_COMPAT_PRIORITY1_PREFERRED: u8 = 64;
pub(crate) const V2_COMPAT_PRIORITY2: u8 = 128;

/// Stratum corresponding to the default PTPv2 clock class (248)
const V1_DEFAULT_STRATUM: u8 = 4;
/// Clock identifier announced for clocks that are not described by PTPv1
/// themselves (our own clock, or a grandmaster learned over PTPv2)
pub(crate) const V1_DEFAULT_CLOCK_IDENTIFIER: [u8; 4] = *b"DFLT";

/// PTPv2 stores the variance with an offset of 0x8000, PTPv1 without it
pub(crate) fn variance_v2_to_v1(variance: u16) -> i16 {
    (variance ^ 0x8000) as i16
}

/// Approximate inverse of [`GrandmasterPropertiesV1::v2_clock_quality`], used
/// for clocks that are not described by PTPv1 themselves
pub(crate) fn stratum_from_v2(clock_quality: ClockQuality) -> u8 {
    match clock_quality.clock_class {
        255 => 255,
        class => class.saturating_sub(248 - V1_DEFAULT_STRATUM).max(1),
    }
}

fn variance_v1_to_v2(variance: i16) -> u16 {
    variance as u16 ^ 0x8000
}

/// PTPv1 identifies clocks by MAC address
pub(crate) fn v1_uuid(identity: ClockIdentity) -> [u8; 6] {
    match identity.0 {
        // EUI-64 made from a MAC address
        [a, b, c, 0xff, 0xfe, d, e, f] => [a, b, c, d, e, f],
        // As created by ClockIdentity::from_mac_address
        [a, b, c, d, e, f, _, _] => [a, b, c, d, e, f],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub(crate) struct GrandmasterPropertiesV1 {
    pub(crate) communication_technology: u8,
    pub(crate) clock_uuid: [u8; 6],
    pub(crate) port_id: u16,
    pub(crate) sequence_id: u16,
    pub(crate) clock_stratum: u8,
    pub(crate) clock_identifier: [u8; 4],
    pub(crate) clock_variance: i16,
    pub(crate) preferred: bool,
    pub(crate) is_boundary_clock: bool
}

impl GrandmasterPropertiesV1 {
    /// Describe a clock known by its PTPv2 properties
    pub(crate) fn from_v2(
        identity: ClockIdentity,
        clock_quality: ClockQuality,
        priority_1: u8,
    ) -> Self {
        Self {
            communication_technology: 1,
            clock_uuid: v1_uuid(identity),
            port_id: 1,
            sequence_id: 0,
            clock_stratum: stratum_from_v2(clock_quality),
            clock_identifier: V1_DEFAULT_CLOCK_IDENTIFIER,
            clock_variance: variance_v2_to_v1(clock_quality.offset_scaled_log_variance),
            preferred: priority_1 < V2_COMPAT_PRIORITY1,
            is_boundary_clock: false,
        }
    }

    /// PTPv2 priority1 equivalent
    pub(crate) fn v2_priority_1(&self) -> u8 {
        if self.preferred {
            V2_COMPAT_PRIORITY1_PREFERRED
        } else {
            V2_COMPAT_PRIORITY1
        }
    }

    /// PTPv2 clock quality equivalent
    ///
    /// The order of strata is preserved, with [`V1_DEFAULT_STRATUM`]
    /// corresponding to the default PTPv2 clock class (248). Otherwise two
    /// clocks of different strata could both consider themselves the best
    /// master.
    pub(crate) fn v2_clock_quality(&self) -> ClockQuality {
        ClockQuality {
            clock_class: self.clock_stratum.saturating_add(248 - V1_DEFAULT_STRATUM),
            clock_accuracy: ClockAccuracy::Unknown, /* TODO: is it possible to fill it??? */
            offset_scaled_log_variance: variance_v1_to_v2(self.clock_variance),
        }
    }
}

impl WireFormat for GrandmasterPropertiesV1 {
    /* fn wire_size(&self) -> usize {
        28
    } */
    fn serialize(&self, buffer: &mut [u8]) -> Result<(), WireFormatError> {
        buffer[0] = 0;
        buffer[1] = self.communication_technology;
        buffer[2..8].copy_from_slice(&self.clock_uuid);
        buffer[8..10].copy_from_slice(&self.port_id.to_be_bytes());
        buffer[10..12].copy_from_slice(&self.sequence_id.to_be_bytes());
        buffer[12] = 0;
        buffer[13] = 0;
        buffer[14] = 0;
        buffer[15] = self.clock_stratum;
        buffer[16..20].copy_from_slice(&self.clock_identifier);
        buffer[20] = 0;
        buffer[21] = 0;
        buffer[22..24].copy_from_slice(&self.clock_variance.to_be_bytes());
        buffer[24] = 0;
        buffer[25] = self.preferred as u8;
        buffer[26] = 0;
        buffer[27] = self.is_boundary_clock as u8;
        Ok(())
    }
    fn deserialize(buffer: &[u8]) -> Result<Self, WireFormatError> {
        match buffer.get(0..28) {
            None => Err(WireFormatError::BufferTooShort),
            Some(buf) => Ok(Self {
                communication_technology: buf[1],
                clock_uuid: buf[2..8].try_into().unwrap(),
                port_id: u16::from_be_bytes(buf[8..10].try_into().unwrap()),
                sequence_id: u16::from_be_bytes(buf[10..12].try_into().unwrap()),
                clock_stratum: buf[15],
                clock_identifier: buf[16..20].try_into().unwrap(),
                clock_variance: i16::from_be_bytes(buf[22..24].try_into().unwrap()),
                preferred: buf[25] > 0,
                is_boundary_clock: buf[27] > 0
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_conversion() {
        let identity = ClockIdentity::from_mac_address([1, 2, 3, 4, 5, 6]);
        let default = GrandmasterPropertiesV1::from_v2(identity, ClockQuality::default(), 128);
        assert!(!default.preferred);
        assert_eq!(default.clock_variance, -23 * 256);
        assert_eq!(default.v2_clock_quality(), ClockQuality::default());
        assert!(GrandmasterPropertiesV1::from_v2(identity, ClockQuality::default(), 127).preferred);

        let class = |clock_stratum| {
            GrandmasterPropertiesV1 {
                clock_stratum,
                ..default
            }
            .v2_clock_quality()
            .clock_class
        };
        assert!(class(3) < class(4) && class(4) < class(255));

        let stratum = |clock_class| {
            stratum_from_v2(ClockQuality {
                clock_class,
                ..Default::default()
            })
        };
        assert_eq!(
            [6, 247, 248, 255].map(stratum),
            [1, 3, V1_DEFAULT_STRATUM, 255]
        );
    }
}
