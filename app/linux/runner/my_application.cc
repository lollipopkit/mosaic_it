#include "my_application.h"

#include <flutter_linux/flutter_linux.h>
#include <glib/gstdio.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <cctype>
#include <cerrno>
#include <csignal>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>

#include "flutter/generated_plugin_registrant.h"

struct _MyApplication {
  GtkApplication parent_instance;
  char** dart_entrypoint_arguments;
  FlMethodChannel* platform_channel;
  gchar* clipboard_dir;
  guint64 clipboard_seq;
};

G_DEFINE_TYPE(MyApplication, my_application, GTK_TYPE_APPLICATION)

namespace {

constexpr guint64 kMaxClipboardPixels = 64ULL * 1024ULL * 1024ULL;

bool is_supported_image_path(const char* path) {
  if (path == nullptr || !g_file_test(path, G_FILE_TEST_IS_REGULAR)) {
    return false;
  }
  const char* dot = std::strrchr(path, '.');
  if (dot == nullptr || dot[1] == '\0') {
    return false;
  }
  std::string ext(dot + 1);
  std::transform(ext.begin(), ext.end(), ext.begin(),
                 [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
  return ext == "png" || ext == "jpg" || ext == "jpeg" || ext == "webp";
}

void remove_dir_files(const gchar* dir_path) {
  if (dir_path == nullptr) return;
  GDir* dir = g_dir_open(dir_path, 0, nullptr);
  if (dir != nullptr) {
    const gchar* name = nullptr;
    while ((name = g_dir_read_name(dir)) != nullptr) {
      g_autofree gchar* child = g_build_filename(dir_path, name, nullptr);
      g_unlink(child);
    }
    g_dir_close(dir);
  }
  g_rmdir(dir_path);
}

bool is_clipboard_owner_alive(const gchar* dir_name) {
  constexpr const char* kPrefix = "unseen-clipboard-";
  if (!g_str_has_prefix(dir_name, kPrefix)) return false;
  const char* pid_start = dir_name + std::strlen(kPrefix);
  char* end = nullptr;
  long parsed = std::strtol(pid_start, &end, 10);
  if (end == pid_start || *end != '-' || parsed <= 0) return false;
  pid_t pid = static_cast<pid_t>(parsed);
  if (pid == getpid()) return true;
  return kill(pid, 0) == 0 || errno == EPERM;
}

void cleanup_stale_clipboard_dirs(const gchar* keep_path) {
  const gchar* tmp = g_get_tmp_dir();
  g_autofree gchar* keep_base =
      keep_path != nullptr ? g_path_get_basename(keep_path) : nullptr;
  const uid_t my_uid = getuid();
  GDir* dir = g_dir_open(tmp, 0, nullptr);
  if (dir == nullptr) return;
  const gchar* name = nullptr;
  while ((name = g_dir_read_name(dir)) != nullptr) {
    if (!g_str_has_prefix(name, "unseen-clipboard-")) continue;
    if (keep_base != nullptr && std::strcmp(name, keep_base) == 0) continue;
    if (is_clipboard_owner_alive(name)) continue;
    g_autofree gchar* full = g_build_filename(tmp, name, nullptr);
    GStatBuf st{};
    // Never follow symlinks in shared /tmp; remove only real dirs owned by us.
    if (g_lstat(full, &st) == 0 && S_ISDIR(st.st_mode) && !S_ISLNK(st.st_mode) &&
        st.st_uid == my_uid) {
      remove_dir_files(full);
    }
  }
  g_dir_close(dir);
}

gchar* ensure_clipboard_dir(MyApplication* self) {
  if (self->clipboard_dir != nullptr &&
      g_file_test(self->clipboard_dir, G_FILE_TEST_IS_DIR)) {
    return self->clipboard_dir;
  }
  g_clear_pointer(&self->clipboard_dir, g_free);
  g_autofree gchar* pattern =
      g_strdup_printf("unseen-clipboard-%ld-XXXXXX", static_cast<long>(getpid()));
  gchar* tmpl = g_build_filename(g_get_tmp_dir(), pattern, nullptr);
  self->clipboard_dir = g_mkdtemp_full(tmpl, 0700);
  if (self->clipboard_dir == nullptr) {
    g_free(tmpl);
  } else {
    cleanup_stale_clipboard_dirs(self->clipboard_dir);
  }
  return self->clipboard_dir;
}

void cleanup_clipboard_dir(MyApplication* self) {
  remove_dir_files(self->clipboard_dir);
  g_clear_pointer(&self->clipboard_dir, g_free);
}

struct ClipboardReadContext {
  MyApplication* app;
  FlMethodCall* call;
};

void clipboard_context_free(ClipboardReadContext* ctx) {
  if (ctx == nullptr) return;
  g_clear_object(&ctx->call);
  g_clear_object(&ctx->app);
  delete ctx;
}

void respond_path_list(ClipboardReadContext* ctx, FlValue* list) {
  g_autoptr(FlMethodResponse) resp =
      FL_METHOD_RESPONSE(fl_method_success_response_new(list));
  fl_method_call_respond(ctx->call, resp, nullptr);
  clipboard_context_free(ctx);
}

void on_clipboard_image_received(GtkClipboard* clipboard, GdkPixbuf* pixbuf,
                                 gpointer user_data) {
  (void)clipboard;
  auto* ctx = static_cast<ClipboardReadContext*>(user_data);
  g_autoptr(FlValue) result = fl_value_new_list();
  if (pixbuf != nullptr) {
    guint64 w = static_cast<guint64>(std::max(0, gdk_pixbuf_get_width(pixbuf)));
    guint64 h = static_cast<guint64>(std::max(0, gdk_pixbuf_get_height(pixbuf)));
    if (w > 0 && h > 0 && w <= kMaxClipboardPixels / h) {
      gchar* dir = ensure_clipboard_dir(ctx->app);
      if (dir != nullptr) {
        ctx->app->clipboard_seq += 1;
        g_autofree gchar* filename = g_strdup_printf(
            "clipboard-%" G_GUINT64_FORMAT ".png", ctx->app->clipboard_seq);
        g_autofree gchar* out_path = g_build_filename(dir, filename, nullptr);
        if (gdk_pixbuf_save(pixbuf, out_path, "png", nullptr, nullptr)) {
          fl_value_append_take(result, fl_value_new_string(out_path));
        } else {
          g_unlink(out_path);
        }
      }
    }
  }
  respond_path_list(ctx, result);
}

void on_clipboard_uris_received(GtkClipboard* clipboard,
                                GtkSelectionData* selection_data,
                                gpointer user_data) {
  (void)clipboard;
  auto* ctx = static_cast<ClipboardReadContext*>(user_data);
  g_autoptr(FlValue) result = fl_value_new_list();
  gchar** uris = gtk_selection_data_get_uris(selection_data);
  if (uris != nullptr) {
    for (gchar** p = uris; *p != nullptr; ++p) {
      g_autofree gchar* filename = g_filename_from_uri(*p, nullptr, nullptr);
      if (is_supported_image_path(filename)) {
        fl_value_append_take(result, fl_value_new_string(filename));
      }
    }
    g_strfreev(uris);
  }
  // When a file list target was offered, return only supported image files and
  // never fall back to bitmap icons.
  respond_path_list(ctx, result);
}

void on_clipboard_targets_received(GtkClipboard* clipboard, GdkAtom* atoms,
                                   gint n_atoms, gpointer user_data) {
  auto* ctx = static_cast<ClipboardReadContext*>(user_data);
  bool has_uris = false;
  bool has_image = false;
  if (atoms != nullptr && n_atoms > 0) {
    GdkAtom uri_atom = gdk_atom_intern_static_string("text/uri-list");
    for (gint i = 0; i < n_atoms; ++i) {
      if (atoms[i] == uri_atom) {
        has_uris = true;
        break;
      }
      g_autofree gchar* name = gdk_atom_name(atoms[i]);
      if (name != nullptr && g_str_has_prefix(name, "image/")) {
        has_image = true;
      }
    }
  }
  if (has_uris) {
    gtk_clipboard_request_contents(
        clipboard, gdk_atom_intern_static_string("text/uri-list"),
        on_clipboard_uris_received, ctx);
    return;
  }
  if (has_image) {
    gtk_clipboard_request_image(clipboard, on_clipboard_image_received, ctx);
    return;
  }
  g_autoptr(FlValue) empty = fl_value_new_list();
  respond_path_list(ctx, empty);
}

void start_read_clipboard_image(MyApplication* self, FlMethodCall* method_call) {
  GtkClipboard* clipboard = gtk_clipboard_get(GDK_SELECTION_CLIPBOARD);
  if (clipboard == nullptr) {
    g_autoptr(FlValue) empty = fl_value_new_list();
    g_autoptr(FlMethodResponse) resp =
        FL_METHOD_RESPONSE(fl_method_success_response_new(empty));
    fl_method_call_respond(method_call, resp, nullptr);
    return;
  }
  auto* ctx = new ClipboardReadContext{
      MY_APPLICATION(g_object_ref(self)),
      FL_METHOD_CALL(g_object_ref(method_call)),
  };
  gtk_clipboard_request_targets(clipboard, on_clipboard_targets_received, ctx);
}

FlMethodResponse* handle_copy_image(FlValue* args) {
  bool ok = false;
  if (args != nullptr && fl_value_get_type(args) == FL_VALUE_TYPE_MAP) {
    FlValue* path_val = fl_value_lookup_string(args, "path");
    if (path_val != nullptr && fl_value_get_type(path_val) == FL_VALUE_TYPE_STRING) {
      const char* path = fl_value_get_string(path_val);
      GtkClipboard* clipboard = gtk_clipboard_get(GDK_SELECTION_CLIPBOARD);
      GdkPixbuf* pixbuf = gdk_pixbuf_new_from_file(path, nullptr);
      if (clipboard != nullptr && pixbuf != nullptr) {
        gtk_clipboard_set_image(clipboard, pixbuf);
        gtk_clipboard_store(clipboard);
        ok = true;
      }
      if (pixbuf != nullptr) {
        g_object_unref(pixbuf);
      }
    }
  }
  g_autoptr(FlValue) result = fl_value_new_bool(ok);
  return FL_METHOD_RESPONSE(fl_method_success_response_new(result));
}

void platform_channel_method_call_cb(FlMethodChannel* channel,
                                     FlMethodCall* method_call,
                                     gpointer user_data) {
  (void)channel;
  MyApplication* self = MY_APPLICATION(user_data);
  const gchar* method = fl_method_call_get_name(method_call);

  if (std::strcmp(method, "readClipboardImage") == 0) {
    start_read_clipboard_image(self, method_call);
    return;
  }

  g_autoptr(FlMethodResponse) response = nullptr;
  if (std::strcmp(method, "copyImage") == 0) {
    response = handle_copy_image(fl_method_call_get_args(method_call));
  } else if (std::strcmp(method, "getIncomingFiles") == 0) {
    g_autoptr(FlValue) empty = fl_value_new_list();
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(empty));
  } else if (std::strcmp(method, "prepareImage") == 0) {
    FlValue* args = fl_method_call_get_args(method_call);
    FlValue* path_val = (args != nullptr && fl_value_get_type(args) == FL_VALUE_TYPE_MAP)
                            ? fl_value_lookup_string(args, "path")
                            : nullptr;
    response = FL_METHOD_RESPONSE(fl_method_success_response_new(path_val));
  } else {
    response = FL_METHOD_RESPONSE(fl_method_not_implemented_response_new());
  }

  fl_method_call_respond(method_call, response, nullptr);
}

}  // namespace

// Called when first Flutter frame received.
static void first_frame_cb(MyApplication* self, FlView* view) {
  gtk_widget_show(gtk_widget_get_toplevel(GTK_WIDGET(view)));
}

// Implements GApplication::activate.
static void my_application_activate(GApplication* application) {
  MyApplication* self = MY_APPLICATION(application);

  GtkWindow* window =
      GTK_WINDOW(gtk_application_window_new(GTK_APPLICATION(application)));
  gtk_window_set_default_size(window, 1280, 720);

  // If you want to use a header bar, uncomment the following lines.
  // Header bars are commonly used in GNOME based desktop environments and
  // allow additional widgets to be added to the title bar.
  // See https://docs.gtk.org/gtk3/class.HeaderBar.html
  // GtkHeaderBar* header_bar = GTK_HEADER_BAR(gtk_header_bar_new());
  // gtk_widget_show(GTK_WIDGET(header_bar));
  // gtk_header_bar_set_show_close_button(header_bar, TRUE);
  // gtk_window_set_titlebar(window, GTK_WIDGET(header_bar));

  gtk_window_set_title(window, "MosaicIt");

  g_autoptr(FlDartProject) project = fl_dart_project_new();
  fl_dart_project_set_dart_entrypoint_arguments(
      project, self->dart_entrypoint_arguments);

  FlView* view = fl_view_new(project);
  GdkRGBA background_color;
  // Background defaults to black, override it here if necessary, e.g. #00000000
  // for transparent.
  gdk_rgba_parse(&background_color, "#000000");
  fl_view_set_background_color(view, &background_color);
  gtk_widget_show(GTK_WIDGET(view));
  gtk_container_add(GTK_CONTAINER(window), GTK_WIDGET(view));

  // Show the window when Flutter renders.
  // Requires the view to be realized so we can start rendering.
  g_signal_connect_swapped(view, "first-frame", G_CALLBACK(first_frame_cb),
                           self);
  gtk_widget_realize(GTK_WIDGET(view));

  fl_register_plugins(FL_PLUGIN_REGISTRY(view));

  g_autoptr(FlStandardMethodCodec) codec = fl_standard_method_codec_new();
  g_clear_object(&self->platform_channel);
  self->platform_channel = fl_method_channel_new(
      fl_engine_get_binary_messenger(fl_view_get_engine(view)),
      "com.lollipopkit.unseen/platform", FL_METHOD_CODEC(codec));
  fl_method_channel_set_method_call_handler(
      self->platform_channel, platform_channel_method_call_cb, self, nullptr);

  gtk_widget_grab_focus(GTK_WIDGET(view));
}

// Implements GApplication::local_command_line.
static gboolean my_application_local_command_line(GApplication* application,
                                                  gchar*** arguments,
                                                  int* exit_status) {
  MyApplication* self = MY_APPLICATION(application);
  // Strip out the first argument as it is the binary name.
  self->dart_entrypoint_arguments = g_strdupv(*arguments + 1);

  g_autoptr(GError) error = nullptr;
  if (!g_application_register(application, nullptr, &error)) {
    g_warning("Failed to register: %s", error->message);
    *exit_status = 1;
    return TRUE;
  }

  g_application_activate(application);
  *exit_status = 0;

  return TRUE;
}

// Implements GApplication::startup.
static void my_application_startup(GApplication* application) {
  // MyApplication* self = MY_APPLICATION(object);

  // Perform any actions required at application startup.

  G_APPLICATION_CLASS(my_application_parent_class)->startup(application);
}

// Implements GApplication::shutdown.
static void my_application_shutdown(GApplication* application) {
  // MyApplication* self = MY_APPLICATION(object);

  // Perform any actions required at application shutdown.

  G_APPLICATION_CLASS(my_application_parent_class)->shutdown(application);
}

// Implements GObject::dispose.
static void my_application_dispose(GObject* object) {
  MyApplication* self = MY_APPLICATION(object);
  if (self->platform_channel != nullptr) {
    fl_method_channel_set_method_call_handler(
        self->platform_channel, nullptr, nullptr, nullptr);
  }
  g_clear_object(&self->platform_channel);
  cleanup_clipboard_dir(self);
  g_clear_pointer(&self->dart_entrypoint_arguments, g_strfreev);
  G_OBJECT_CLASS(my_application_parent_class)->dispose(object);
}

static void my_application_class_init(MyApplicationClass* klass) {
  G_APPLICATION_CLASS(klass)->activate = my_application_activate;
  G_APPLICATION_CLASS(klass)->local_command_line =
      my_application_local_command_line;
  G_APPLICATION_CLASS(klass)->startup = my_application_startup;
  G_APPLICATION_CLASS(klass)->shutdown = my_application_shutdown;
  G_OBJECT_CLASS(klass)->dispose = my_application_dispose;
}

static void my_application_init(MyApplication* self) {}

MyApplication* my_application_new() {
  // Set the program name to the application ID, which helps various systems
  // like GTK and desktop environments map this running application to its
  // corresponding .desktop file. This ensures better integration by allowing
  // the application to be recognized beyond its binary name.
  g_set_prgname(APPLICATION_ID);

  return MY_APPLICATION(g_object_new(my_application_get_type(),
                                     "application-id", APPLICATION_ID, "flags",
                                     G_APPLICATION_NON_UNIQUE, nullptr));
}
