#![allow(clippy::unwrap_used)]

use pumpkin_core::item::potion::{BannedPotionRemoval, PotionContents};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    BundleContentsImpl, ContainerImpl, DataComponentImpl, PotionContentsImpl,
};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;

#[allow(clippy::needless_pass_by_value)]
fn potion(item: &'static Item, variant: Potion) -> ItemStack {
    let mut stack = ItemStack::new(1, item);
    stack.set_data_component(PotionContentsImpl {
        potion_id: Some(variant.id.into()),
        custom_color: None,
        custom_effects: Vec::new(),
        custom_name: None,
    });
    stack
}

fn banned(item: &'static Item, variant: &Potion) -> bool {
    PotionContents::is_banned_potion_variant(&potion(
        item,
        Potion {
            id: variant.id,
            name: variant.name,
            effects: variant.effects,
        },
    ))
}

#[test]
fn matches_banned_forms_only_on_potion_items() {
    for variant in [
        Potion::HARMING,
        Potion::STRONG_HARMING,
        Potion::POISON,
        Potion::LONG_POISON,
        Potion::STRONG_POISON,
        Potion::TURTLE_MASTER,
        Potion::LONG_TURTLE_MASTER,
        Potion::STRONG_TURTLE_MASTER,
        Potion::SLOWNESS,
        Potion::LONG_SLOWNESS,
        Potion::STRONG_SLOWNESS,
    ] {
        for item in [&Item::POTION, &Item::SPLASH_POTION, &Item::LINGERING_POTION] {
            assert!(
                banned(item, &variant),
                "item {:?}, potion id {}",
                item,
                variant.id
            );
        }
        assert!(!banned(&Item::TIPPED_ARROW, &variant));
    }

    let mut custom_only = ItemStack::new(1, &Item::POTION);
    custom_only.set_data_component(PotionContentsImpl {
        potion_id: None,
        custom_color: Some(0x123456),
        custom_effects: Vec::new(),
        custom_name: Some("custom".to_owned()),
    });
    assert!(!PotionContents::is_banned_potion_variant(&custom_only));
    assert!(!banned(&Item::POTION, &Potion::HEALING));
}

#[test]
fn cleans_nested_containers_and_preserves_other_items_and_selection() {
    let mut root = ItemStack::new(1, &Item::SHULKER_BOX);
    let unrelated = ItemStack::new(3, &Item::DIAMOND);
    let nested = ItemStack::new(1, &Item::BUNDLE);
    let mut nested = nested;
    nested.set_data_component(BundleContentsImpl {
        items: vec![
            potion(&Item::SPLASH_POTION, Potion::POISON),
            unrelated.clone(),
            potion(&Item::LINGERING_POTION, Potion::LONG_SLOWNESS),
        ],
        selected_item: 1,
    });
    root.set_data_component(ContainerImpl {
        items: vec![
            (2, potion(&Item::POTION, Potion::HARMING)),
            (7, unrelated.clone()),
            (11, nested),
        ],
    });

    let outcome = PotionContents::remove_banned_potions(&mut root);
    assert_eq!(outcome.removed, 3);
    assert_eq!(outcome.retained_with_item_data, 0);
    assert_eq!(outcome.retained_uninspectable, 0);
    assert!(!outcome.depth_limit_reached);
    assert!(!outcome.unscanned);
    assert!(outcome.is_complete());
    let contents = root.get_data_component::<ContainerImpl>().unwrap();
    assert_eq!(
        contents
            .items
            .iter()
            .map(|(slot, _)| *slot)
            .collect::<Vec<_>>(),
        [7, 11]
    );
    assert!(contents.items[0].1.are_equal(&unrelated));
    let bundle = contents.items[1]
        .1
        .get_data_component::<BundleContentsImpl>()
        .unwrap();
    assert_eq!(bundle.items.len(), 1);
    assert!(bundle.items[0].are_equal(&unrelated));
    assert_eq!(bundle.selected_item, 0);
}

#[test]
fn unchanged_stack_is_not_patched_and_deep_container_is_reported() {
    let mut unchanged = ItemStack::new(1, &Item::DIAMOND);
    let before = unchanged.patch.len();
    assert_eq!(
        PotionContents::remove_banned_potions(&mut unchanged),
        BannedPotionRemoval::default()
    );
    assert_eq!(unchanged.patch.len(), before);

    let mut deep = potion(&Item::POTION, Potion::POISON);
    for _ in 0..17 {
        let mut parent = ItemStack::new(1, &Item::SHULKER_BOX);
        parent.set_data_component(ContainerImpl {
            items: vec![(0, deep)],
        });
        deep = parent;
    }
    let outcome = PotionContents::remove_banned_potions(&mut deep);
    assert!(outcome.depth_limit_reached);
    assert!(!outcome.is_complete());
    assert_eq!(outcome.removed, 0);
}

#[test]
fn ordinary_name_and_lore_do_not_keep_banned_potion() {
    let mut stack = potion(&Item::POTION, Potion::POISON);
    stack.set_custom_name("named".to_owned());
    let outcome = PotionContents::remove_banned_potions(&mut stack);
    assert_eq!(outcome.removed, 1);
    assert!(stack.is_empty());
}

#[test]
fn mismatched_potion_contents_component_is_retained_as_uninspectable() {
    let mut stack = potion(&Item::POTION, Potion::POISON);
    if let Some((_, component)) = stack
        .patch
        .iter_mut()
        .find(|(id, _)| *id == DataComponent::PotionContents)
    {
        *component = Some(Box::new(ContainerImpl { items: vec![] }));
    }
    assert!(!PotionContents::is_banned_potion_variant(&stack));
    let outcome = PotionContents::remove_banned_potions(&mut stack);
    assert_eq!(outcome.removed, 0);
    assert_eq!(outcome.retained_uninspectable, 1);
    assert!(!outcome.is_complete());
    assert!(!stack.is_empty());
}

#[test]
fn embedded_items_keep_banned_potion_and_make_result_incomplete() {
    let mut stack = potion(&Item::POTION, Potion::POISON);
    stack.set_data_component(ContainerImpl {
        items: vec![(4, ItemStack::new(1, &Item::DIAMOND))],
    });
    let outcome = PotionContents::remove_banned_potions(&mut stack);
    assert_eq!(outcome.removed, 0);
    assert_eq!(outcome.retained_with_item_data, 1);
    assert!(!outcome.is_complete());
    assert!(!stack.is_empty());
}

#[test]
fn duplicate_shadowed_item_component_is_not_discarded() {
    let mut stack = potion(&Item::POTION, Potion::POISON);
    let id = <ContainerImpl as DataComponentImpl>::get_enum();
    stack.set_data_component(ContainerImpl { items: vec![] });
    stack.patch.push((
        id,
        Some(Box::new(ContainerImpl {
            items: vec![(3, ItemStack::new(1, &Item::DIAMOND))],
        })),
    ));
    let outcome = PotionContents::remove_banned_potions(&mut stack);
    assert_eq!(outcome.retained_with_item_data, 1);
    assert!(!stack.is_empty());
}

#[test]
fn empty_nested_stack_is_preserved() {
    let mut root = ItemStack::new(1, &Item::SHULKER_BOX);
    let mut empty = ItemStack::new(1, &Item::DIAMOND);
    empty.clear();
    root.set_data_component(ContainerImpl {
        items: vec![(5, empty)],
    });
    let outcome = PotionContents::remove_banned_potions(&mut root);
    assert_eq!(outcome.removed, 0);
    assert_eq!(
        root.get_data_component::<ContainerImpl>().unwrap().items[0].0,
        5
    );
    let _ = DataComponent::Container;
}
