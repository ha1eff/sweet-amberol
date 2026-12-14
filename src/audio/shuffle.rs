// SPDX-FileCopyrightText: 2022  Emmanuele Bassi
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;

use glib::clone;
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use rand::prelude::*;

mod imp {
    use glib::{ParamSpec, ParamSpecObject, Value};
    use once_cell::sync::Lazy;

    use super::*;

    #[derive(Debug, Default)]
    pub struct ShuffleListModel {
        pub model: RefCell<Option<gio::ListModel>>,
        pub items_changed_handler: RefCell<Option<glib::SignalHandlerId>>,
        pub shuffle: RefCell<Option<Vec<u32>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ShuffleListModel {
        const NAME: &'static str = "ShuffleListModel";
        type Type = super::ShuffleListModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for ShuffleListModel {
        fn dispose(&self) {
            if let Some(model) = self.model.take() {
                if let Some(handler) = self.items_changed_handler.take() {
                    model.disconnect(handler);
                }
            }
        }

        fn properties() -> &'static [ParamSpec] {
            static PROPERTIES: Lazy<Vec<ParamSpec>> = Lazy::new(|| {
                vec![ParamSpecObject::builder::<gio::ListModel>("model")
                    .explicit_notify()
                    .build()]
            });

            PROPERTIES.as_ref()
        }

        fn property(&self, _id: usize, pspec: &ParamSpec) -> Value {
            match pspec.name() {
                "model" => self.model.borrow().to_value(),
                _ => unimplemented!(),
            }
        }

        fn set_property(&self, _id: usize, value: &Value, pspec: &ParamSpec) {
            match pspec.name() {
                "model" => self
                    .obj()
                    .set_model(value.get::<gio::ListModel>().ok().as_ref()),
                _ => unimplemented!(),
            };
        }
    }

    impl ListModelImpl for ShuffleListModel {
        fn item_type(&self) -> glib::Type {
            if let Some(ref model) = *self.model.borrow() {
                return model.item_type();
            }

            glib::Object::static_type()
        }

        fn n_items(&self) -> u32 {
            if let Some(ref model) = *self.model.borrow() {
                return model.n_items();
            }

            0
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            if let Some(ref model) = *self.model.borrow() {
                if let Some(ref shuffle) = *self.shuffle.borrow() {
                    if let Some(shuffled_pos) = shuffle.get(position as usize) {
                        return model.item(*shuffled_pos);
                    }
                }
                return model.item(position);
            }

            None
        }
    }
}

glib::wrapper! {
    pub struct ShuffleListModel(ObjectSubclass<imp::ShuffleListModel>)
        @implements gio::ListModel;
}

impl Default for ShuffleListModel {
    fn default() -> Self {
        Self::new(gio::ListModel::NONE)
    }
}

impl ShuffleListModel {
    pub fn new(model: Option<&impl IsA<gio::ListModel>>) -> Self {
        glib::Object::builder::<Self>()
            .property("model", model.map(|m| m.as_ref()))
            .build()
    }

    pub fn model(&self) -> Option<gio::ListModel> {
        self.imp().model.borrow().as_ref().cloned()
    }

    pub fn set_model(&self, model: Option<&gio::ListModel>) {
        let imp = self.imp();
        if let Some(previous) = imp.model.take() {
            if let Some(handler) = imp.items_changed_handler.take() {
                previous.disconnect(handler);
            }
        }
        imp.shuffle.take();
        if let Some(model) = model {
            imp.model.replace(Some(model.clone()));
            let handler = model.connect_items_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |model, position, removed, added| {
                    let mapped_position = {
                        let mut shuffle = this.imp().shuffle.borrow_mut();
                        match shuffle.as_mut() {
                            Some(shuffle) if removed > 0 && model.n_items() == 0 => {
                                // Release the old queue's positions while keeping shuffle enabled.
                                *shuffle = Vec::new();
                                Some(0)
                            }
                            Some(shuffle) if (position as usize) < shuffle.len() => {
                                Some(shuffle[position as usize])
                            }
                            Some(shuffle) => {
                                // New items are appended to the backing model.
                                // Keep the shuffle map valid until the queue
                                // moves those positions to the desired place.
                                let start = shuffle.len() as u32;
                                for index in 0..added {
                                    shuffle.push(start + index);
                                }
                                Some(position)
                            }
                            None => None,
                        }
                    };

                    this.items_changed(mapped_position.unwrap_or(position), removed, added);
                }
            ));
            imp.items_changed_handler.replace(Some(handler));
        }

        self.notify("model");
    }

    pub fn shuffled(&self) -> bool {
        self.imp().shuffle.borrow().is_some()
    }

    pub fn reshuffle(&self, anchor: u32) {
        if let Some(ref model) = *self.imp().model.borrow() {
            let n_songs = model.n_items();
            let mut rng = rand::rng();

            let mut positions: Vec<u32> = (0..n_songs).collect();
            if let Some(last) = n_songs.checked_sub(1) {
                let anchor = anchor.min(last) as usize;
                if anchor == last as usize {
                    positions[..anchor].shuffle(&mut rng);
                } else {
                    positions[anchor + 1..].shuffle(&mut rng);
                }
            }

            self.imp().shuffle.replace(Some(positions));
            self.items_changed(0, model.n_items(), model.n_items());
        } else {
            self.imp().shuffle.replace(None);
        }
    }

    /// Moves the last `count` entries of the shuffle map directly after
    /// `model_position`. The backing model has already had those items
    /// appended, so this is used by "Play Next" without reshuffling the
    /// rest of the queue.
    pub fn insert_positions_after(&self, model_position: u32, count: u32) {
        let Some(ref model) = *self.imp().model.borrow() else {
            return;
        };

        let n_items = model.n_items();
        {
            let mut shuffle = self.imp().shuffle.borrow_mut();
            let Some(shuffle) = shuffle.as_mut() else {
                return;
            };

            let count = count as usize;
            if count == 0 || shuffle.len() < count {
                return;
            }

            let start = shuffle.len() - count;
            let insert_at = (model_position as usize).saturating_add(1).min(start);
            shuffle[insert_at..].rotate_right(count);
        }

        self.items_changed(0, n_items, n_items);
    }

    pub fn unshuffle(&self) {
        if let Some(ref model) = *self.imp().model.borrow() {
            self.imp().shuffle.replace(None);
            self.items_changed(0, model.n_items(), model.n_items());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_next_keeps_shuffle_order_and_releases_the_model() {
        let store = gio::ListStore::new::<glib::Object>();
        let model = ShuffleListModel::new(Some(&store));
        let weak = model.downgrade();

        model.reshuffle(0);
        let songs: Vec<glib::Object> = (0..5).map(|_| glib::Object::new()).collect();
        store.splice(0, 0, &songs[..3]);
        model.reshuffle(1);
        assert_eq!(model.item(0).as_ref(), Some(&songs[0]));
        assert_eq!(model.item(1).as_ref(), Some(&songs[1]));

        store.splice(3, 0, &songs[3..]);
        model.insert_positions_after(1, 2);
        let actual: Vec<_> = (0..model.n_items())
            .map(|i| model.item(i).unwrap())
            .collect();
        let expected = [0, 1, 3, 4, 2].map(|i| songs[i].clone());
        assert_eq!(actual, expected);

        store.remove_all();
        assert!(model.shuffled());
        assert_eq!(model.imp().shuffle.borrow().as_ref().unwrap().capacity(), 0);
        store.splice(0, 0, &songs[1..3]);
        assert_eq!(model.item(0).as_ref(), Some(&songs[1]));
        assert_eq!(model.item(1).as_ref(), Some(&songs[2]));

        drop(model);
        assert!(weak.upgrade().is_none());
    }
}
