//! What a write does to the vector of one event.

use uuid::Uuid;

use crate::vectors::UnitVector;

/// What a write does to the vector of an event.
pub enum Change {
    Put(Uuid, u64, UnitVector),
    Skip(Uuid),
    Remove(Uuid),
}

impl Change {
    pub const fn event_id(&self) -> Uuid {
        let (Self::Put(id, ..) | Self::Skip(id) | Self::Remove(id)) = self;
        *id
    }

    /// What it takes while it waits for a copy to be read.
    pub const fn bytes(&self) -> usize {
        let numbers = if let Self::Put(_, _, vector) = self { vector.dimension() } else { 0 };
        numbers * size_of::<f32>() + size_of::<Self>()
    }
}
