import gi
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk, GLib, Gdk

GLib.set_prgname("DesktopFixture")
GLib.set_application_name("DesktopFixture")
Gtk.init()
w = Gtk.Window(title="Isolated desktop")
w.set_default_size(320, 200)
b = Gtk.Button(label="Before")
b.connect("clicked", lambda b: b.set_label("Clicked"))
keys = Gtk.EventControllerKey()
def key_pressed(controller, keyval, code, modifiers):
    if keyval == Gdk.KEY_a and b.get_label() == "Clicked":
        b.set_label("Typed")
    return False
keys.connect("key-pressed", key_pressed)
w.add_controller(keys)
w.set_child(b)
w.fullscreen()
w.present()
b.grab_focus()
GLib.MainLoop().run()
