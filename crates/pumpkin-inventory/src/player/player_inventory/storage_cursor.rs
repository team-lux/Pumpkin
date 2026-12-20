use super::{
    ItemStack, NbtCompound, NbtTag, PlayerInventory, PoisonError, TransferSlot, quick_withdraw,
};

// Plugin slot keys always contain a colon. This key belongs to the player.
const CURSOR: &str = "Carried";

pub struct SpreadCell<'a> {
    pub target: TransferSlot<'a>,
    pub index: u8,
    pub display: u8,
    pub expected: ItemStack,
}

pub struct SpreadResult {
    pub cells: Vec<(u8, ItemStack)>,
    pub remainder: ItemStack,
}

#[derive(Clone, Copy)]
pub enum StorageThrow {
    Cursor(bool),
    Cell(bool),
}

impl StorageThrow {
    pub fn stack(self, cell: &ItemStack, carried: &ItemStack) -> Option<ItemStack> {
        let (stack, all) = match self {
            Self::Cursor(all) if cell.is_empty() => (carried, all),
            Self::Cell(all) if carried.is_empty() => (cell, all),
            _ => return None,
        };
        (!stack.is_empty()).then(|| stack.copy_with_count(if all { stack.item_count } else { 1 }))
    }
}

#[derive(Clone, Copy)]
pub struct CursorMove<'a> {
    pub throw: Option<StorageThrow>,
    pub creative_clone: bool,
    pub carried: &'a ItemStack,
    pub right: bool,
    pub withdraw_only: bool,
    pub display: u8,
    pub window: Option<u8>,
    pub distribute: Option<u8>,
}

fn read(map: &NbtCompound, key: &str) -> Option<ItemStack> {
    if map.get(key).is_none() {
        return Some(ItemStack::EMPTY.clone());
    }
    let tag = map.get_compound(key)?;
    let item = ItemStack::read_item_stack(tag)?;
    (!item.is_empty() && item.to_nbt().as_ref() == Some(tag)).then_some(item)
}

fn write(map: &mut NbtCompound, key: &str, stack: &ItemStack) -> bool {
    if stack.is_empty() {
        map.child_tags.remove(key);
        return true;
    }
    let Some(tag) = stack.to_nbt() else {
        return false;
    };
    if !ItemStack::read_item_stack(&tag)
        .is_some_and(|s| s.are_equal(stack) && s.to_nbt().as_ref() == Some(&tag))
    {
        return false;
    }
    map.put_compound(key, tag);
    true
}

impl CursorMove<'_> {
    pub fn result(self, cell: &ItemStack) -> Option<(ItemStack, ItemStack)> {
        let mut cell = cell.clone();
        let mut hand = self.carried.clone();
        if let Some(drop) = self.throw {
            if self.creative_clone || self.distribute.is_some() {
                return None;
            }
            let amount = drop.stack(&cell, &hand)?.item_count;
            match drop {
                StorageThrow::Cell(_) => cell.decrement(amount),
                StorageThrow::Cursor(_) => hand.decrement(amount),
            }
        } else if self.creative_clone {
            if !hand.is_empty()
                || cell.is_empty()
                || self.withdraw_only
                || self.distribute.is_some()
            {
                return None;
            }
            hand = cell.copy_with_count(cell.get_max_stack_size());
        } else if hand.is_empty() {
            if cell.is_empty() || self.distribute.is_some() {
                return None;
            }
            hand = cell.split(if self.right {
                cell.item_count.div_ceil(2)
            } else {
                cell.item_count
            });
        } else if self.withdraw_only {
            return None;
        } else if cell.is_empty() || cell.are_items_and_components_equal(&hand) {
            let requested = self
                .distribute
                .unwrap_or(if self.right { 1 } else { hand.item_count });
            let room = hand
                .get_max_stack_size()
                .saturating_sub(if cell.is_empty() { 0 } else { cell.item_count });
            let n = requested.min(room).min(hand.item_count);
            if n == 0 {
                return None;
            }
            if cell.is_empty() {
                cell = hand.split(n);
            } else {
                cell.increment(n);
                hand.decrement(n);
            }
        } else if self.distribute.is_none() {
            std::mem::swap(&mut cell, &mut hand);
        } else {
            return None;
        }
        if hand.is_empty() {
            hand = ItemStack::EMPTY.clone();
        }
        if cell.is_empty() {
            cell = ItemStack::EMPTY.clone();
        }
        Some((cell, hand))
    }
}

impl PlayerInventory {
    pub fn spread_storage(
        &self,
        source: Option<u8>,
        expected: &ItemStack,
        share: Option<u8>,
        cells: Vec<SpreadCell<'_>>,
        commit: impl FnOnce(&[ItemStack], &NbtTag, Vec<NbtCompound>) -> bool,
    ) -> Option<SpreadResult> {
        if cells.is_empty()
            || cells.len() > 90
            || expected.is_empty()
            || (matches!(share, None | Some(0)) && source.is_some())
        {
            return None;
        }
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut extra = slots
            .clone()
            .unwrap_or_else(|| NbtTag::Compound(NbtCompound::new()));
        let NbtTag::Compound(map) = &mut extra else {
            return None;
        };
        let mut proposed = main.to_vec();
        let mut hand = match source {
            Some(i) => proposed.get(usize::from(i))?.clone(),
            None => read(map, CURSOR)?,
        };
        if !hand.are_equal(expected) || hand.to_nbt() != expected.to_nbt() {
            return None;
        }
        let mut shared = Vec::new();
        let mut updates = Vec::new();
        for SpreadCell {
            target,
            index,
            display,
            expected,
        } in cells
        {
            let next = if share == Some(0) {
                let limit = hand.get_max_stack_size();
                if !expected.is_empty()
                    && (!hand.are_items_and_components_equal(&expected)
                        || expected.item_count >= limit)
                {
                    return None;
                }
                hand.copy_with_count(limit)
            } else if let Some(share) = share {
                let (next, left) = CursorMove {
                    throw: None,
                    creative_clone: false,
                    carried: &hand,
                    right: false,
                    withdraw_only: false,
                    display,
                    window: None,
                    distribute: Some(share),
                }
                .result(&expected)?;
                hand = left;
                next
            } else {
                if expected.is_empty() || !hand.are_items_and_components_equal(&expected) {
                    return None;
                }
                let amount = expected
                    .item_count
                    .min(hand.get_max_stack_size().saturating_sub(hand.item_count));
                if amount == 0 {
                    return None;
                }
                hand.increment(amount);
                if amount == expected.item_count {
                    ItemStack::EMPTY.clone()
                } else {
                    expected.copy_with_count(expected.item_count - amount)
                }
            };
            match target {
                TransferSlot::Main => {
                    if source.is_some() {
                        return None;
                    }
                    let slot = proposed.get_mut(usize::from(index))?;
                    if !slot.are_equal(&expected) || slot.to_nbt() != expected.to_nbt() {
                        return None;
                    }
                    *slot = next;
                    continue;
                }
                TransferSlot::Personal(owner, i) => {
                    let key = format!("{owner}:{i}");
                    if !read(map, &key)?.are_equal(&expected) || !write(map, &key, &next) {
                        return None;
                    }
                }
                TransferSlot::Shared(mut data) => {
                    if !read(&data, "Item")?.are_equal(&expected)
                        || !write(&mut data, "Item", &next)
                    {
                        return None;
                    }
                    shared.push(data);
                }
            }
            updates.push((display, next));
        }
        if let Some(i) = source {
            proposed[usize::from(i)] = hand.clone();
        } else if !write(map, CURSOR, &hand) {
            return None;
        }
        if !commit(&proposed, &extra, shared) {
            return None;
        }
        main.clone_from_slice(&proposed);
        *slots = Some(extra);
        Some(SpreadResult {
            cells: updates,
            remainder: hand,
        })
    }

    pub fn pending_storage_cursor(&self) -> Option<ItemStack> {
        let slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let NbtTag::Compound(map) = slots.as_ref()? else {
            return None;
        };
        read(map, CURSOR).filter(|item| !item.is_empty())
    }

    pub fn return_storage_cursor(&self) {
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(NbtTag::Compound(map)) = slots.as_mut() else {
            return;
        };
        let Some(mut hand) = read(map, CURSOR) else {
            return;
        };
        if hand.is_empty() {
            return;
        }
        let mut next = main.to_vec();
        quick_withdraw(&mut next, &mut hand);
        if write(map, CURSOR, &hand) {
            main.clone_from_slice(&next);
        }
    }

    pub(super) fn move_storage_cursor(
        &self,
        target: TransferSlot<'_>,
        index: usize,
        expected: &ItemStack,
        action: CursorMove<'_>,
        commit: impl FnOnce(&[ItemStack], Option<&NbtTag>, Option<NbtCompound>) -> bool,
    ) -> bool {
        let mut main = self
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut slots = self
            .plugin_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut extra = slots
            .clone()
            .unwrap_or_else(|| NbtTag::Compound(NbtCompound::new()));
        let NbtTag::Compound(map) = &mut extra else {
            return false;
        };
        if !read(map, CURSOR).is_some_and(|s| s.are_equal(action.carried)) {
            return false;
        }
        let Some((cell, hand)) = action.result(expected) else {
            return false;
        };
        if !write(map, CURSOR, &hand) {
            return false;
        }
        if matches!(action.throw, Some(StorageThrow::Cursor(_))) {
            if !matches!(target, TransferSlot::Main) || !commit(&main, Some(&extra), None) {
                return false;
            }
            *slots = Some(extra);
            return true;
        }
        let mut proposed = main.to_vec();
        let is_main = matches!(target, TransferSlot::Main);
        let mut shared = None;
        match target {
            TransferSlot::Main => {
                if index >= Self::MAIN_SIZE
                    || !main[index].are_equal(expected)
                    || main[index].to_nbt() != expected.to_nbt()
                {
                    return false;
                }
                proposed[index] = cell;
            }
            TransferSlot::Personal(owner, slot) => {
                let key = format!("{owner}:{slot}");
                if !read(map, &key).is_some_and(|s| s.are_equal(expected))
                    || !write(map, &key, &cell)
                {
                    return false;
                }
            }
            TransferSlot::Shared(mut data) => {
                if !read(&data, "Item").is_some_and(|s| s.are_equal(expected))
                    || !write(&mut data, "Item", &cell)
                {
                    return false;
                }
                shared = Some(data);
            }
        }
        if !commit(&proposed, Some(&extra), shared) {
            return false;
        }
        *slots = Some(extra);
        if is_main {
            main[index] = proposed[index].clone();
        }
        true
    }
}
