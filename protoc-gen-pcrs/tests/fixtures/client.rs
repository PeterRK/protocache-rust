#![allow(
    non_snake_case,
    non_camel_case_types,
    dead_code,
    unused_imports,
    unused_variables
)]
// Inclusion under an arbitrary parent module also checks relative type paths.
#[cfg(not(feature = "bundle"))]
mod bindings {
    include!("shared.pc.rs");
    include!("global.pc.rs");
    include!("names.pc.rs");
    include!("shared.pc-ex.rs");
    include!("global.pc-ex.rs");
    include!("names.pc-ex.rs");
}
#[cfg(feature = "bundle")]
mod bindings {
    include!("pcrs-mod.rs");
}
use bindings::*;
use protocache_core::{Buffer, MutableField};

fn check_nested_writeback(count: usize) {
    let mut source = NewEnvelopeMutable::New();
    let mut child = NewChildMutable::New();
    *child.value() = 7;
    *child.extra() = "stored by a newer schema".into();
    *source.child() = child.clone();
    for i in 0..count {
        // Exercise inline cells as well as referenced messages and string keys.
        let mut item = if i % 3 == 0 {
            NewChildMutable::New()
        } else {
            child.clone()
        };
        *item.value() = i as i32 + 1;
        source.children().push(item.clone());
        source
            .objects()
            .insert(format!("long map key number {i}"), item);
    }
    *source.trailer() = "sibling stored after the map".into();
    *source.scalar() = 19; // Low bits resemble a wire offset.
    let words = source.SerializeWords().unwrap();
    let mut matching = NewEnvelopeMutable::FromWords(&words).unwrap();
    assert_eq!(matching.children().len(), count);
    assert_eq!(matching.objects().len(), count);
    assert_eq!(matching.SerializeWords().unwrap().len(), words.len());
    let mut old = OldEnvelopeMutable::FromWords(&words).unwrap();
    assert_eq!(old.SerializeWords().unwrap(), words);
    let _ = old.child();
    assert_eq!(old.children().len(), count);
    assert_eq!(old.objects().len(), count);
    let encoded = old.SerializeWords().unwrap();
    assert!(encoded.len() <= words.len());
    let view = app::inner::NewEnvelope::FromWords(&encoded).unwrap();
    let child = view.child().unwrap();
    assert_eq!(child.value(), 7);
    if child.HasField(app::inner::NewChild::EXTRA_FIELD_ID) {
        assert_eq!(child.extra(), Some("stored by a newer schema"));
    }
    assert_eq!(view.scalar(), 19);
    assert_eq!(view.trailer(), Some("sibling stored after the map"));
    for i in 0..count {
        let key = format!("long map key number {i}");
        let array_item = view.children().unwrap().get(i).unwrap();
        let map_item = view.objects().unwrap().find_str(&key).unwrap().1;
        for item in [array_item, map_item] {
            assert_eq!(item.value(), i as i32 + 1);
            if item.HasField(app::inner::NewChild::EXTRA_FIELD_ID) {
                assert_ne!(i % 3, 0);
                assert_eq!(item.extra(), Some("stored by a newer schema"));
            }
        }
    }
}

fn check_unknown_tail() {
    use app::inner::{NewChild, NewEnvelope, OldChild, OldEnvelope};
    let mut child = NewChildMutable::New();
    *child.extra() = "long retired payload".into();
    let encoded = child.SerializeWords().unwrap();
    assert!(OldChild::Detect(&encoded).is_none());
    assert_eq!(
        OldChildMutable::FromWords(&encoded)
            .unwrap()
            .SerializeWords()
            .unwrap(),
        [0]
    );

    let mut root = NewEnvelopeMutable::New();
    *root.child() = child.clone(); // This child becomes empty when rebuilt.
    *child.value() = 17;
    root.children().push(child.clone());
    root.objects().insert("key".into(), child);
    *root.appended() = "unknown extended-section field".into();
    let words = root.SerializeWords().unwrap();
    assert!(OldEnvelope::Detect(&words).is_none());
    for edit in [false, true] {
        let mut old = OldEnvelopeMutable::FromWords(&words).unwrap();
        if edit {
            *old.scalar() = 42;
        }
        let encoded = old.SerializeWords().unwrap();
        let out = NewEnvelope::FromWords(&encoded).unwrap();
        assert!(!out.HasField(NewEnvelope::APPENDED_FIELD_ID));
        assert!(!out.HasField(NewEnvelope::CHILD_FIELD_ID));
        assert_eq!(out.scalar(), if edit { 42 } else { 0 });
        for item in [
            out.children().unwrap().get(0).unwrap(),
            out.objects().unwrap().find_str("key").unwrap().1,
        ] {
            assert_eq!(item.value(), 17);
            if item.HasField(NewChild::EXTRA_FIELD_ID) {
                assert_eq!(item.extra(), Some("long retired payload"));
            }
        }
    }
    let mut known = OldChildMutable::New();
    *known.value() = 7;
    let words = known.SerializeWords().unwrap();
    let mut enclosing = words.clone();
    enclosing.extend_from_slice(&[111, 222, 333]);
    assert_eq!(
        OldChildMutable::FromWords(&enclosing)
            .unwrap()
            .SerializeWords()
            .unwrap(),
        words
    );
}

fn check_optional_presence() {
    use app::inner::Presence;
    let id = Presence::VALUE_FIELD_ID;
    assert!(!Presence::FromWords(&[0]).unwrap().HasField(id));
    // Field 1 has a one-word slot containing an explicitly encoded zero.
    let input = [0x100, 0];
    let view = Presence::FromWords(&input).unwrap();
    assert!(view.HasField(id));
    assert_eq!(view.value(), 0);
    let mut value = PresenceMutable::FromWords(&input).unwrap();
    assert_eq!(value.SerializeWords().unwrap(), input);
    *value.value() = 0;
    assert!(value.HasField(id));
    let words = value.SerializeWords().unwrap();
    assert!(!Presence::FromWords(&words).unwrap().HasField(id));
}

fn check_legacy_payload_order() {
    use app::inner::{TextEnvelope, TextPair};
    assert!(TextPair::Detect(&[0x100, u32::MAX]).is_none());
    let mut root = TextEnvelopeMutable::New();
    *root.child().first() = "first long string in physical order".into();
    *root.child().second() = "second long string in physical order".into();
    *root.marker() = 7;
    let mut words = root.SerializeWords().unwrap();
    let view = protocache_core::MessageView::new(&words).unwrap();
    let child_len = view.field(0).unwrap().object_words().unwrap().len();
    let start = words.len() - child_len;
    // Legacy low-level writers could store the second field's payload first.
    // Offsets are relative to each field's own cell.
    let first = words[start + 1];
    let second = words[start + 2];
    assert_eq!((first & 3, second & 3), (3, 3));
    words[start + 1] = second + 4;
    words[start + 2] = first - 4;
    let size = words.len();
    words.extend_from_slice(&[111, 222, 333]);
    assert_eq!(TextPair::Detect(&words[start..]).unwrap().len(), child_len);
    assert_eq!(TextEnvelope::Detect(&words).unwrap().len(), size);
    for access_child in [false, true] {
        let mut restored = TextEnvelopeMutable::FromWords(&words).unwrap();
        if access_child {
            let _ = restored.child();
        }
        *restored.marker() = 8;
        let encoded = restored.SerializeWords().unwrap();
        assert_eq!(encoded.len(), size);
        let view = TextEnvelope::FromWords(&encoded).unwrap();
        assert_eq!(view.marker(), 8);
        let child = view.child().unwrap();
        assert_eq!(child.first(), Some("second long string in physical order"));
        assert_eq!(child.second(), Some("first long string in physical order"));
    }
}

#[cfg(not(feature = "bundle"))]
fn main() {
    check_roundtrip();
}

#[cfg(feature = "bundle")]
fn main() {
    check_roundtrip();
    let mut peer = PeerMutable::New();
    *peer.root().child().name() = "same package".into();
    let words = peer.SerializeWords().unwrap();
    assert_eq!(
        app::inner::Peer::FromWords(&words)
            .unwrap()
            .root()
            .unwrap()
            .child()
            .unwrap()
            .name(),
        Some("same package")
    );

    let mut other = OtherMutable::New();
    *other.local().value() = 71;
    let words = other.SerializeWords().unwrap();
    let local: app::inner::Common<'_> = app::r#type::self_::Other::FromWords(&words)
        .unwrap()
        .local()
        .unwrap();
    assert_eq!(local.value(), 71);
}

fn check_roundtrip() {
    let mut branch = BranchMutable::New();
    let mut leaf = BranchMutable::New();
    *leaf.value() = 42;
    branch.children().push(leaf);
    let words = branch.SerializeWords().unwrap();
    let children = app::inner::Branch::FromWords(&words)
        .unwrap()
        .children()
        .unwrap();
    assert_eq!(children.values().get(0).unwrap().value(), 42);

    check_optional_presence();
    check_legacy_payload_order();
    let mut colliding = type_2Mutable::New();
    *colliding.HasField_() = 17;
    *colliding.default_() = 23;
    *colliding.VALUE_FIELD_ID_() = 29;
    *colliding._view__() = "value".into();
    let words = colliding.SerializeWords().unwrap();
    let view = app::inner::type_2::FromWords(&words).unwrap();
    assert!(view.HasField(app::inner::type_2::HASFIELD_FIELD_ID));
    assert_eq!(
        (view.HasField_(), view.default_(), view.VALUE_FIELD_ID_()),
        (17, 23, 29)
    );
    assert_eq!(view._view__(), Some("value"));
    check_unknown_tail();
    for count in [1, 4, 16, 64, 128] {
        check_nested_writeback(count);
    }
    let mut keywords = KeywordsMutable::New();
    *keywords.r#type() = "value".into();
    *keywords.self_() = 5;
    *keywords.r#gen() = 9;
    let id = app::inner::Keywords::TYPE_FIELD_ID;
    assert!(!keywords.HasField(id));
    let words = keywords.SerializeWords().unwrap();
    let view = app::inner::Keywords::FromWords(&words).unwrap();
    assert!(view.HasField(id));
    assert_eq!(
        (view.r#type(), view.self_(), view.r#gen()),
        (Some("value"), 5, 9)
    );
    let mut restored = KeywordsMutable::FromWords(&words).unwrap();
    restored.r#type().clear();
    assert!(restored.HasField(id));
    let words = restored.SerializeWords().unwrap();
    assert!(
        !app::inner::Keywords::FromWords(&words)
            .unwrap()
            .HasField(id)
    );
    assert_eq!(app::inner::Synonym::OTHER, app::inner::Synonym::FIRST);
    assert_eq!(app::inner::Synonym::OTHER as i32, -1);
    assert_eq!(RetiredMutable::New().SerializeWords().unwrap(), [0]);
    assert_eq!(
        RetiredMutable::FromWords(&[0])
            .unwrap()
            .SerializeWords()
            .unwrap(),
        [0]
    );

    let _ = PlainMutable_2::New();
    let _ = FieldView_2Mutable::New();
    let mut root = RootMutable::New();
    *root.child().name() = "external".into();
    let mut object = shared_types_CommonMutable::New();
    *object.name() = "array".into();
    root.children().push(object);
    let mut object = shared_types_CommonMutable::New();
    *object.name() = "map".into();
    root.objects().insert("key".into(), object);
    root.flags().push(true);
    root.flags().push(false);
    let mut object = shared_types_CommonMutable::New();
    *object.name() = "alias map".into();
    root.entries().insert("alias".into(), object);
    *root.plain().value() = 17;
    let mut local = app_inner_CommonMutable::New();
    *local.value() = 42;
    let mut buffer = Buffer::new();
    let words = root.SerializeIntoBuffer(&mut buffer).unwrap();
    let view = app::inner::Root::FromWords(words).unwrap();
    let child: shared::types::Common<'_> = view.child().unwrap();
    assert_eq!(child.name(), Some("external"));
    assert_eq!(
        view.children().unwrap().get(0).unwrap().name(),
        Some("array")
    );
    assert_eq!(
        view.objects().unwrap().find_str("key").unwrap().1.name(),
        Some("map")
    );
    assert!(view.flags().unwrap().values().get(0).unwrap());
    assert!(!view.flags().unwrap().values().get(1).unwrap());
    assert_eq!(
        view.entries()
            .unwrap()
            .entries()
            .find_str("alias")
            .unwrap()
            .1
            .name(),
        Some("alias map")
    );
    assert_eq!(view.plain().unwrap().value(), 17);
    assert_eq!(app::inner::Root::Detect(words).unwrap(), words);
    let mut borrowed = RootMutable::FromWords(words).unwrap();
    *borrowed.child().name() = "changed".into();
    assert!(borrowed.is_dirty());
    let changed = borrowed.SerializeWords().unwrap();
    let changed = app::inner::Root::FromWords(&changed).unwrap();
    assert_eq!(changed.child().unwrap().name(), Some("changed"));
    assert_eq!(
        changed.objects().unwrap().find_str("key").unwrap().1.name(),
        Some("map")
    );

    let mut a = AMutable::New();
    a.items().push(1);
    *a.child().value() = 7;
    let words = a.SerializeWords().unwrap();
    let view = app::inner::A::FromWords(&words).unwrap();
    let _: app::inner::A_Items<'_> = view.items().unwrap();
    let _: app::inner::A_B<'_> = view.child().unwrap();
    assert_eq!(view.items().unwrap().values().get(0), Some(1));
    let mut b = BMutable::New();
    b.items().push(2);
    let words = b.SerializeWords().unwrap();
    let _: app::inner::B_Items<'_> = app::inner::B::FromWords(&words).unwrap().items().unwrap();
    let _ = app::inner::A_Mode::ONE;
    let _ = app::inner::B_Mode::TWO;
    let _ = AB_2Mutable::New();

    let empty = NodeMutable::New();
    let words = empty.SerializeWords().unwrap();
    assert!(
        app::inner::Node::FromWords(&words)
            .unwrap()
            .child()
            .is_none()
    );
    let mut node = NodeMutable::New();
    *node.child().child().value() = 99;
    node.children().push(NodeMutable::New());
    node.objects().insert("empty".into(), NodeMutable::New());
    let words = node.SerializeWords().unwrap();
    let view = app::inner::Node::FromWords(&words).unwrap();
    assert_eq!(view.child().unwrap().child().unwrap().value(), 99);
    assert_eq!(view.children().unwrap().len(), 1);
    assert_eq!(
        view.objects().unwrap().find_str("empty").unwrap().1.value(),
        0
    );
    assert_eq!(app::inner::Node::Detect(&words).unwrap(), words.as_slice());
    let mut node = NodeMutable::FromWords(&words).unwrap();
    *node.child().child().value() = 100;
    let words = node.SerializeWords().unwrap();
    assert_eq!(
        app::inner::Node::FromWords(&words)
            .unwrap()
            .child()
            .unwrap()
            .child()
            .unwrap()
            .value(),
        100
    );

    let mut cycle = CyclicAMutable::New();
    *cycle.peer().peer().value() = 23;
    let clone = cycle.clone();
    *cycle.peer().peer().value() = 24;
    let words = clone.SerializeWords().unwrap();
    let view = app::inner::CyclicA::FromWords(&words).unwrap();
    assert_eq!(view.peer().unwrap().peer().unwrap().value(), 23);
    assert_eq!(
        app::inner::CyclicA::Detect(&words).unwrap(),
        words.as_slice()
    );
    let mut restored = CyclicAMutable::FromWords(&words).unwrap();
    *restored.peer().peer().value() = 25;
    let words = restored.SerializeWords().unwrap();
    assert_eq!(
        app::inner::CyclicA::FromWords(&words)
            .unwrap()
            .peer()
            .unwrap()
            .peer()
            .unwrap()
            .value(),
        25
    );
}
