import gi
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk, GLib, Gdk

GLib.set_prgname("DesktopFixture")
GLib.set_application_name("DesktopFixture")
Gtk.init()
# A focus ring that fades in when a session presses its first key, and goes
# seconds later, changes the screen between a test's screenshot and its input.
still = Gtk.CssProvider()
still.load_from_data(b"* { outline: none; transition: none; }", -1)
Gtk.StyleContext.add_provider_for_display(Gdk.Display.get_default(), still, 800)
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
