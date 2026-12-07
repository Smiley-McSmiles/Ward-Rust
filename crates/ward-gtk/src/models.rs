//! GObject wrapper types for GTK4 `gio::ListStore` / `ListView` models.

use std::cell::{Cell, RefCell};

use gtk4::glib;
use gtk4::glib::subclass::prelude::*;
use ward_core::{ChatRuntime, ContactRuntime, MessageView};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ChatObject {
        pub data: RefCell<Option<ChatRuntime>>,
        pub rev: Cell<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ChatObject {
        const NAME: &'static str = "WardChatObject";
        type Type = super::ChatObject;
        type ParentType = glib::Object;
    }

    impl ObjectImpl for ChatObject {}

    #[derive(Default)]
    pub struct ContactObject {
        pub data: RefCell<Option<ContactRuntime>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ContactObject {
        const NAME: &'static str = "WardContactObject";
        type Type = super::ContactObject;
        type ParentType = glib::Object;
    }

    impl ObjectImpl for ContactObject {}

    #[derive(Default)]
    pub struct MessageObject {
        pub data: RefCell<Option<MessageView>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MessageObject {
        const NAME: &'static str = "WardMessageObject";
        type Type = super::MessageObject;
        type ParentType = glib::Object;
    }

    impl ObjectImpl for MessageObject {}
}

glib::wrapper! {
    pub struct ChatObject(ObjectSubclass<imp::ChatObject>);
}

impl ChatObject {
    pub fn new(chat: ChatRuntime) -> Self {
        let obj: Self = glib::Object::new();
        *obj.imp().data.borrow_mut() = Some(chat);
        obj
    }

    pub fn get(&self) -> ChatRuntime {
        self.imp().data.borrow().as_ref().expect("ChatObject initialized").clone()
    }

    pub fn set(&self, chat: ChatRuntime) {
        *self.imp().data.borrow_mut() = Some(chat);
        let r = self.imp().rev.get().wrapping_add(1);
        self.imp().rev.set(r);
    }

    pub fn id(&self) -> i64 {
        self.imp().data.borrow().as_ref().map(|c| c.row.id).unwrap_or(0)
    }
}

glib::wrapper! {
    pub struct ContactObject(ObjectSubclass<imp::ContactObject>);
}

impl ContactObject {
    pub fn new(contact: ContactRuntime) -> Self {
        let obj: Self = glib::Object::new();
        *obj.imp().data.borrow_mut() = Some(contact);
        obj
    }

    pub fn get(&self) -> ContactRuntime {
        self.imp().data.borrow().as_ref().expect("ContactObject initialized").clone()
    }

    pub fn set(&self, contact: ContactRuntime) {
        *self.imp().data.borrow_mut() = Some(contact);
    }
}

glib::wrapper! {
    pub struct MessageObject(ObjectSubclass<imp::MessageObject>);
}

impl MessageObject {
    pub fn new(msg: MessageView) -> Self {
        let obj: Self = glib::Object::new();
        *obj.imp().data.borrow_mut() = Some(msg);
        obj
    }

    pub fn get(&self) -> MessageView {
        self.imp().data.borrow().as_ref().expect("MessageObject initialized").clone()
    }

    pub fn set(&self, msg: MessageView) {
        *self.imp().data.borrow_mut() = Some(msg);
    }
}
