package com.logosforgestudios.rustudio;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.Log;

/**
 * Lightweight Foreground Service that keeps the Rust Discord Rich Presence
 * background worker alive while Rustudio is backgrounded or the screen is locked.
 *
 * All Android 12+/13+/14+ foreground-service, notification, and network-callback
 * calls are guarded in try/catch blocks so missing notification permissions or
 * OEM background restrictions never crash the process.
 */
public class DiscordPresenceService extends Service {
    public static final String ACTION_START =
            "com.logosforgestudios.rustudio.action.DISCORD_PRESENCE_START";
    public static final String ACTION_STOP =
            "com.logosforgestudios.rustudio.action.DISCORD_PRESENCE_STOP";

    private static final String TAG = "MobileStudioDiscord";
    private static final String CHANNEL_ID = "rustudio_discord_presence";
    private static final String CHANNEL_NAME = "MobileStudio Discord Presence";
    private static final String CHANNEL_DESC = "Discord Rich Presence active in background";
    private static final int NOTIFICATION_ID = 0x52534450;
    private static final long NETWORK_NOTIFY_DEBOUNCE_MS = 350L;

    private static volatile boolean foregroundActive = false;
    public static boolean isForegroundActive() { return foregroundActive; }

    private PowerManager.WakeLock presenceWakeLock;
    private ConnectivityManager connectivityManager = null;
    private ConnectivityManager.NetworkCallback networkCallback = null;
    private volatile boolean hadInitialNetwork = false;
    private volatile int lastTransportMask = -1;
    private volatile long lastNetworkNotifyMs = 0L;

    @Override
    public void onCreate() {
        super.onCreate();
        ensureNotificationChannel();
        registerNetworkCallback();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stopForegroundSafe();
            stopSelf();
            return START_NOT_STICKY;
        }
        // A restarted service cannot recreate the editor-owned Rust SDK worker.
        if (intent == null || !startForegroundSafe()) {
            stopSelf();
            return START_NOT_STICKY;
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onTaskRemoved(Intent rootIntent) {
        try { RustudioActivity.nativeOnAppClosed(); } catch (Throwable ignored) {}
        stopForegroundSafe();
        stopSelf();
        super.onTaskRemoved(rootIntent);
    }

    @Override
    public void onDestroy() {
        unregisterNetworkCallback();
        stopForegroundSafe();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private void ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT < 26) {
            return;
        }
        try {
            NotificationManager nm =
                    (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm == null) {
                return;
            }
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL_ID,
                    CHANNEL_NAME,
                    NotificationManager.IMPORTANCE_LOW
            );
            channel.setDescription(CHANNEL_DESC);
            channel.setShowBadge(false);
            channel.setSound(null, null);
            channel.enableVibration(false);
            channel.enableLights(false);
            nm.createNotificationChannel(channel);
        } catch (Throwable t) {
            Log.w(TAG, "Failed to create Discord presence notification channel", t);
        }
    }

    private Notification buildNotification() {
        Notification.Builder builder = new Notification.Builder(this, CHANNEL_ID);
        int icon = android.R.drawable.stat_notify_sync;
        try {
            if (getApplicationInfo() != null && getApplicationInfo().icon != 0) {
                icon = getApplicationInfo().icon;
            }
        } catch (Throwable ignored) {
        }
        builder.setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentTitle(CHANNEL_NAME)
                .setContentText(CHANNEL_DESC)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setCategory(Notification.CATEGORY_SERVICE)
                .setVisibility(Notification.VISIBILITY_PUBLIC);
        try {
            Intent launch = new Intent(this, RustudioActivity.class);
            launch.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
            int piFlags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
            PendingIntent pi = PendingIntent.getActivity(this, 0, launch, piFlags);
            if (pi != null) {
                builder.setContentIntent(pi);
            }
        } catch (Throwable ignored) {
        }
        return builder.build();
    }

    // Android 14+ (API 34) callback; omit @Override so android-33 javac compiles cleanly.
    public void onTimeout(int startId) {
        stopForegroundSafe();
        stopSelf();
    }

    // Android 15+ (API 35) callback; omit @Override so android-33 javac compiles cleanly.
    public void onTimeout(int startId, int fgsType) {
        stopForegroundSafe();
        stopSelf();
    }

    private boolean startForegroundSafe() {
        try {
            ensureNotificationChannel();
            Notification notification = buildNotification();
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(
                        NOTIFICATION_ID,
                        notification,
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
                );
            } else {
                startForeground(NOTIFICATION_ID, notification);
            }
            foregroundActive = true;
            // Keep the SDK callback worker scheduled when the screen is off.
            // Released whenever presence is disabled or the service stops.
            try {
                if (presenceWakeLock == null) {
                    PowerManager pm = (PowerManager) getSystemService(POWER_SERVICE);
                    if (pm != null) {
                        presenceWakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "MobileStudio:DiscordPresence");
                        presenceWakeLock.setReferenceCounted(false);
                    }
                }
                if (presenceWakeLock != null && !presenceWakeLock.isHeld()) presenceWakeLock.acquire();
            } catch (Throwable t) { Log.w(TAG, "Discord wake lock unavailable", t); }
            return true;
        } catch (Throwable t) {
            foregroundActive = false;
            Log.w(TAG, "Unable to promote DiscordPresenceService to foreground", t);
            return false;
        }
    }

    private void stopForegroundSafe() {
        foregroundActive = false;
        try {
            if (presenceWakeLock != null && presenceWakeLock.isHeld()) presenceWakeLock.release();
        } catch (Throwable ignored) {}
        presenceWakeLock = null;
        try {
            stopForeground(STOP_FOREGROUND_REMOVE);
        } catch (Throwable ignored) {
        }
    }

    private static int transportMask(NetworkCapabilities caps) {
        if (caps == null) {
            return 0;
        }
        int mask = 0;
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
            mask |= 1;
        }
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) {
            mask |= 2;
        }
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) {
            mask |= 4;
        }
        return mask;
    }

    private void notifyNativeNetworkChange() {
        long now = SystemClock.elapsedRealtime();
        if (now - lastNetworkNotifyMs < NETWORK_NOTIFY_DEBOUNCE_MS) {
            return;
        }
        lastNetworkNotifyMs = now;
        try {
            RustudioActivity.nativeOnNetworkChanged();
        } catch (Throwable ignored) {
        }
    }

    private void registerNetworkCallback() {
        if (networkCallback != null) {
            return;
        }
        try {
            connectivityManager =
                    (ConnectivityManager) getSystemService(Context.CONNECTIVITY_SERVICE);
            if (connectivityManager == null) {
                return;
            }
            hadInitialNetwork = false;
            lastTransportMask = -1;
            networkCallback = new ConnectivityManager.NetworkCallback() {
                @Override
                public void onAvailable(Network network) {
                    if (!hadInitialNetwork) {
                        hadInitialNetwork = true;
                        return;
                    }
                    notifyNativeNetworkChange();
                }

                @Override
                public void onLost(Network network) {
                    notifyNativeNetworkChange();
                }

                @Override
                public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) {
                    int mask = transportMask(caps);
                    int prev = lastTransportMask;
                    lastTransportMask = mask;
                    if (prev != -1 && prev != mask) {
                        notifyNativeNetworkChange();
                    }
                }
            };
            connectivityManager.registerDefaultNetworkCallback(networkCallback);
        } catch (Throwable t) {
            Log.w(TAG, "Failed to register DiscordPresenceService NetworkCallback", t);
            networkCallback = null;
        }
    }

    private void unregisterNetworkCallback() {
        if (connectivityManager != null && networkCallback != null) {
            try {
                connectivityManager.unregisterNetworkCallback(networkCallback);
            } catch (Throwable ignored) {
            }
        }
        networkCallback = null;
    }
}
