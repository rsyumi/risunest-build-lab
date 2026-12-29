// Loaded into the app with LD_PRELOAD. Gives every page the script of the checks before the scripts of the app, and an input method.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <webkit2/webkit2.h>

/** An input method that gives the text which the driver writes into a pipe. */
typedef struct { WebKitInputMethodContext parent; char *text; } AppRunInput;
typedef struct { WebKitInputMethodContextClass parent; } AppRunInputClass;
G_DEFINE_TYPE(AppRunInput, app_run_input, WEBKIT_TYPE_INPUT_METHOD_CONTEXT)

static void app_run_input_preedit(WebKitInputMethodContext *context, char **text, GList **underlines, guint *cursor) {
    const char *now = ((AppRunInput *)context)->text;
    if (text) *text = g_strdup(now);
    if (underlines) *underlines = NULL;
    if (cursor) *cursor = g_utf8_strlen(now, -1);
}
static void app_run_input_init(AppRunInput *input) { input->text = g_strdup(""); }
static void app_run_input_class_init(AppRunInputClass *type) { type->parent.get_preedit = app_run_input_preedit; }

static GtkWidget *view_in(GtkWidget *widget) {
    if (WEBKIT_IS_WEB_VIEW(widget)) return widget;
    GtkWidget *found = NULL;
    if (GTK_IS_CONTAINER(widget)) {
        GList *children = gtk_container_get_children(GTK_CONTAINER(widget));
        for (GList *child = children; child && !found; child = child->next) found = view_in(child->data);
        g_list_free(children);
    }
    return found;
}

/** A line is the text that is being composed, after a +, or the text that is accepted, after a =. */
static gboolean composed(GIOChannel *channel, GIOCondition condition, gpointer unused) {
    static AppRunInput *input;
    if (!input) {
        input = g_object_new(app_run_input_get_type(), NULL);
        GList *windows = gtk_window_list_toplevels();
        GtkWidget *view = NULL;
        for (GList *window = windows; window && !view; window = window->next) view = view_in(window->data);
        g_list_free(windows);
        webkit_web_view_set_input_method_context(WEBKIT_WEB_VIEW(view), WEBKIT_INPUT_METHOD_CONTEXT(input));
    }
    char *line;
    gsize end;
    while (g_io_channel_read_line(channel, &line, NULL, &end, NULL) == G_IO_STATUS_NORMAL) {
        line[end] = '\0';
        gboolean accepted = line[0] == '=', begins = !accepted && !*input->text;
        g_free(input->text);
        input->text = g_strdup(accepted ? "" : line + 1);
        if (begins) g_signal_emit_by_name(input, "preedit-started");
        if (accepted) g_signal_emit_by_name(input, "committed", line + 1);
        g_signal_emit_by_name(input, accepted ? "preedit-finished" : "preedit-changed");
        g_free(line);
    }
    return G_SOURCE_CONTINUE;
}

void webkit_user_content_manager_add_script(WebKitUserContentManager *manager, WebKitUserScript *script) {
    static void (*add)(WebKitUserContentManager *, WebKitUserScript *);
    if (!add) add = dlsym(RTLD_NEXT, "webkit_user_content_manager_add_script");
    const char *path = g_getenv("RISUNEST_APP_RUN_SCRIPT");
    char *source = NULL;
    if (path && !g_object_get_data(G_OBJECT(manager), "app-run") && g_file_get_contents(path, &source, NULL, NULL)) {
        g_object_set_data(G_OBJECT(manager), "app-run", GINT_TO_POINTER(1));
        WebKitUserScript *own = webkit_user_script_new(source, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME, WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
        add(manager, own);
        webkit_user_script_unref(own);
        g_free(source);
        g_io_add_watch(g_io_channel_unix_new(open(g_getenv("RISUNEST_APP_RUN_INPUT"), O_RDWR | O_NONBLOCK)), G_IO_IN, composed, NULL);
    }
    add(manager, script);
}
