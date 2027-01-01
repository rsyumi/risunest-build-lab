package io.github.rsyumi.risunest.relay;

import android.app.Instrumentation;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.os.Bundle;
import android.util.Log;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.FileInputStream;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;

/**
 * Only the app's own user can open the debugging socket of its WebView on a phone, and a shell is not allowed to become that user for a release build.
 * This runs beside the app in a process of its own and opens the socket for the driver. One line asks: `forward <pid>` answers with a local port, `read <path>` with the text of a file.
 */
public final class Relay extends Instrumentation {
    private static final String TAG = "AppRunRelay";
    private int port;

    @Override
    public void onCreate(Bundle arguments) {
        super.onCreate(arguments);
        port = Integer.parseInt(arguments.getString("port"));
        start();
    }

    @Override
    public void onStart() {
        try (ServerSocket server = open(port)) {
            while (true) {
                Socket socket = server.accept();
                run(() -> serve(socket));
            }
        } catch (Exception error) {
            Log.e(TAG, "the relay ended", error);
        }
    }

    private interface Work { void run() throws Exception; }

    private static void run(Work work) {
        new Thread(() -> {
            try {
                work.run();
            } catch (Exception error) {
                Log.w(TAG, String.valueOf(error));
            }
        }).start();
    }

    private static ServerSocket open(int port) throws Exception {
        return new ServerSocket(port, 50, InetAddress.getByName("127.0.0.1"));
    }

    private static void serve(Socket socket) throws Exception {
        try (Socket own = socket) {
            String[] words = new BufferedReader(new InputStreamReader(own.getInputStream())).readLine().split(" ", 2);
            byte[] answer = words[0].equals("forward") ? forward(words[1]).getBytes() : words[0].equals("read") ? read(words[1]) : "ready".getBytes();
            own.getOutputStream().write(answer);
        }
    }

    private static byte[] read(String path) {
        ByteArrayOutputStream text = new ByteArrayOutputStream();
        try (InputStream file = new FileInputStream(path)) {
            pump(file, text);
        } catch (Exception error) {
            return ("error " + error).getBytes();
        }
        return text.toByteArray();
    }

    private static String forward(String pid) throws Exception {
        ServerSocket server = open(0);
        run(() -> {
            while (true) {
                Socket near = server.accept();
                near.setTcpNoDelay(true);
                run(() -> join(near, pid));
            }
        });
        return String.valueOf(server.getLocalPort());
    }

    private static void join(Socket near, String pid) throws Exception {
        LocalSocket far = new LocalSocket();
        try {
            far.connect(new LocalSocketAddress("webview_devtools_remote_" + pid));
        } catch (Exception error) {
            close(near, far);
            throw error;
        }
        run(() -> {
            try {
                pump(near.getInputStream(), far.getOutputStream());
            } finally {
                end(near, far);
            }
        });
        try {
            pump(far.getInputStream(), near.getOutputStream());
        } finally {
            end(near, far);
        }
    }

    private static void pump(InputStream from, OutputStream to) throws Exception {
        byte[] part = new byte[256 * 1024];
        for (int count; (count = from.read(part)) > 0; ) to.write(part, 0, count);
    }

    /** A close alone leaves the other thread in its read. */
    private static void end(Socket near, LocalSocket far) {
        try {
            far.shutdownInput();
            far.shutdownOutput();
        } catch (Exception ignored) {
        }
        close(near, far);
    }

    private static void close(Closeable... all) {
        for (Closeable one : all) {
            try {
                one.close();
            } catch (Exception ignored) {
            }
        }
    }
}
