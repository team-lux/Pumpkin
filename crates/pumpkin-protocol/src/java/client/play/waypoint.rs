use std::io::Write;

use crate::packet::MultiVersionJavaPacket;
use crate::ser::NetworkWriteExt;
use crate::{ClientPacket, VarInt, WritingError};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::version::JavaMinecraftVersion;
use uuid::Uuid;

/// Clientbound play waypoint packet id on 1.21.6 and 1.21.7.
pub const WAYPOINT_PACKET_ID_1_21_6: i32 = 131;
/// Clientbound play waypoint packet id on 1.21.9 and 1.21.11.
pub const WAYPOINT_PACKET_ID_1_21_9: i32 = 136;
/// Clientbound play waypoint packet id on 26.1 and 26.2.
pub const WAYPOINT_PACKET_ID_26_1: i32 = 138;
/// Clientbound play waypoint packet id on 26.3.
pub const WAYPOINT_PACKET_ID_26_3: i32 = 141;
/// Clientbound play waypoint packet id on 26.4 and newer.
pub const WAYPOINT_PACKET_ID_26_4: i32 = 142;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum WaypointOperation {
    Track = 0,
    Untrack = 1,
    Update = 2,
}

#[derive(Clone, Debug)]
pub enum WaypointTarget {
    Position(BlockPos),
    Chunk { x: i32, z: i32 },
    Azimuth(f32),
    Empty,
}

#[derive(Clone, Debug)]
pub struct WaypointIcon<'a> {
    pub style: Option<&'a str>,
    pub color: i32,
}

#[derive(Clone, Debug)]
pub struct TrackedWaypoint<'a> {
    pub identifier: Uuid,
    pub icon: Option<WaypointIcon<'a>>,
    pub target: WaypointTarget,
}

impl TrackedWaypoint<'_> {
    #[must_use]
    pub const fn empty(identifier: Uuid) -> Self {
        Self {
            identifier,
            icon: None,
            target: WaypointTarget::Empty,
        }
    }

    #[must_use]
    pub const fn set_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'_>>,
        position: BlockPos,
    ) -> TrackedWaypoint<'_> {
        TrackedWaypoint {
            identifier,
            icon,
            target: WaypointTarget::Position(position),
        }
    }
}

/// Syncs tracked waypoints (`ClientboundTrackedWaypointPacket`) to client.
pub struct CWaypoint<'a> {
    pub operation: WaypointOperation,
    pub waypoint: TrackedWaypoint<'a>,
}

impl MultiVersionJavaPacket for CWaypoint<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        match version {
            JavaMinecraftVersion::V_1_21_6 | JavaMinecraftVersion::V_1_21_7 => {
                WAYPOINT_PACKET_ID_1_21_6
            }
            JavaMinecraftVersion::V_1_21_9 | JavaMinecraftVersion::V_1_21_11 => {
                WAYPOINT_PACKET_ID_1_21_9
            }
            JavaMinecraftVersion::V_26_1 | JavaMinecraftVersion::V_26_2 => WAYPOINT_PACKET_ID_26_1,
            JavaMinecraftVersion::V_26_3 => WAYPOINT_PACKET_ID_26_3,
            JavaMinecraftVersion::V_26_4 | JavaMinecraftVersion::V_26_4_1 => {
                WAYPOINT_PACKET_ID_26_4
            }
            _ => -1,
        }
    }
}

impl<'a> CWaypoint<'a> {
    #[must_use]
    pub const fn new(operation: WaypointOperation, waypoint: TrackedWaypoint<'a>) -> Self {
        Self {
            operation,
            waypoint,
        }
    }

    #[must_use]
    pub const fn remove(identifier: Uuid) -> Self {
        Self {
            operation: WaypointOperation::Untrack,
            waypoint: TrackedWaypoint::empty(identifier),
        }
    }

    #[must_use]
    pub const fn add_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'a>>,
        position: BlockPos,
    ) -> Self {
        Self {
            operation: WaypointOperation::Track,
            waypoint: TrackedWaypoint::set_position(identifier, icon, position),
        }
    }

    #[must_use]
    pub const fn update_position(
        identifier: Uuid,
        icon: Option<WaypointIcon<'a>>,
        position: BlockPos,
    ) -> Self {
        Self {
            operation: WaypointOperation::Update,
            waypoint: TrackedWaypoint::set_position(identifier, icon, position),
        }
    }
}

impl ClientPacket for CWaypoint<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_var_int(&VarInt(self.operation as i32))?;
        // TrackedWaypoint uses Either<UUID, String>; UUID is the left branch.
        write.write_bool(true)?;
        write.write_uuid(&self.waypoint.identifier)?;

        // Even an untrack carries a style key. Only the three RGB bytes are optional.
        let icon = self.waypoint.icon.as_ref();
        match icon.and_then(|icon| icon.style) {
            Some(style) if !style.contains(':') => {
                write.write_string(&format!("minecraft:{style}"))?
            }
            Some(style) => write.write_string(style)?,
            None => write.write_string("minecraft:default")?,
        }
        write.write_bool(icon.is_some())?;
        if let Some(icon) = icon {
            let [_, red, green, blue] = icon.color.to_be_bytes();
            write.write_u8(red)?;
            write.write_u8(green)?;
            write.write_u8(blue)?;
        }

        match &self.waypoint.target {
            WaypointTarget::Empty => write.write_var_int(&VarInt(0))?,
            WaypointTarget::Position(pos) => {
                write.write_var_int(&VarInt(1))?;
                write.write_var_int(&VarInt(pos.0.x))?;
                write.write_var_int(&VarInt(pos.0.y))?;
                write.write_var_int(&VarInt(pos.0.z))?;
            }
            WaypointTarget::Chunk { x, z } => {
                write.write_var_int(&VarInt(2))?;
                write.write_var_int(&VarInt(*x))?;
                write.write_var_int(&VarInt(*z))?;
            }
            WaypointTarget::Azimuth(angle) => {
                write.write_var_int(&VarInt(3))?;
                write.write_f32_be(*angle)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waypoint_packet_ids_follow_client_version() {
        use JavaMinecraftVersion as V;

        // Ids from the multiversion packet-id table (clientbound play WAYPOINT).
        for (version, expected) in [
            (V::V_1_21_6, 131),
            (V::V_1_21_7, 131),
            (V::V_1_21_9, 136),
            (V::V_1_21_11, 136),
            (V::V_26_1, 138),
            (V::V_26_2, 138),
            (V::V_26_3, 141),
            (V::V_26_4, 142),
            (V::V_26_4_1, 142),
        ] {
            assert_eq!(CWaypoint::to_id(version), expected, "{version}");
        }
        // The packet does not exist before 1.21.6.
        assert_eq!(CWaypoint::to_id(V::V_1_21_5), -1);
        assert_eq!(CWaypoint::to_id(V::V_1_21), -1);
        assert_eq!(CWaypoint::to_id(V::Unknown), -1);
    }
}
