package com.vvremote.android.link.input;

import android.content.Context;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

import java.lang.ref.WeakReference;

/**
 * 让串流画面视图（上游 StreamView）在需要时成为屏幕键盘的输入目标，并负责呼出、收起屏幕键盘。
 *
 * <p>上游原来用已弃用的 {@code InputMethodManager.toggleSoftInput}：画面视图不是“文字编辑框”，新版安卓上基本呼不出键盘。
 * 这里的做法：只有在要呼出键盘时，画面视图才自称文字编辑框（{@link #isEditor}），给输入法一个只发按键的输入连接
 * （{@code inputType = TYPE_NULL}，输入法把每个键当按键事件发来，走上游原有的按键处理）；然后让它获得焦点、
 * 重新开始输入，再请求显示键盘（Android 11 起用 {@code WindowInsetsController.show(ime())}，同时调用 {@code showSoftInput}）。
 * 收起时反过来：隐藏键盘，画面视图不再自称编辑框（免得接实体键盘时输入法的工具条一直出来）。
 *
 * <p>上游 StreamView 里只加了两个转到这里的方法（onCheckIsTextEditor、onCreateInputConnection）。
 * 只在界面线程上使用。
 */
public final class ImeTarget {
    private ImeTarget() {}

    /** 屏幕键盘打出的按键经过输入连接时通知（用来让“锁住一次”的修饰键按完一个键后自动抬起）。 */
    public interface KeyObserver {
        /** 一个普通键（非修饰键）已经按完、或一段文字已经发出。 */
        void onImeKeyDone();
    }

    private static WeakReference<View> target = new WeakReference<>(null);
    private static KeyObserver observer;
    private static final Handler main = new Handler(Looper.getMainLooper());

    public static void setKeyObserver(KeyObserver o) {
        observer = o;
    }

    /** 上游 StreamView.onCheckIsTextEditor 调这里。 */
    public static boolean isEditor(View v) {
        return v != null && target.get() == v;
    }

    /** 上游 StreamView.onCreateInputConnection 调这里。 */
    public static InputConnection createInputConnection(View v, EditorInfo out) {
        if (!isEditor(v)) {
            return null;
        }
        out.inputType = InputType.TYPE_NULL;
        out.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_ACTION_NONE;
        out.initialSelStart = 0;
        out.initialSelEnd = 0;
        return new KeyOnlyConnection(v);
    }

    /** 让 {@code v} 成为输入目标并呼出屏幕键盘。 */
    public static void show(final View v) {
        target = new WeakReference<>(v);
        v.setFocusable(true);
        v.setFocusableInTouchMode(true);
        if (!v.hasFocus()) {
            v.requestFocus();
        }
        final InputMethodManager imm = imm(v);
        if (imm == null) {
            return;
        }
        // 视图已经有焦点时，输入法不会自己重新询问 onCreateInputConnection，要手动重新开始
        imm.restartInput(v);
        // 等输入法接上这个视图（下一帧）再请求显示
        v.post(() -> {
            if (!isEditor(v)) {
                return;
            }
            imm.showSoftInput(v, 0);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController c = v.getWindowInsetsController();
                if (c != null) {
                    c.show(WindowInsets.Type.ime());
                }
            }
        });
    }

    /** 收起屏幕键盘，{@code v} 不再是输入目标。 */
    public static void hide(View v) {
        InputMethodManager imm = imm(v);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsetsController c = v.getWindowInsetsController();
            if (c != null) {
                c.hide(WindowInsets.Type.ime());
            }
        }
        if (imm != null) {
            imm.hideSoftInputFromWindow(v.getWindowToken(), 0);
        }
        release(v);
    }

    /** {@code v} 不再是输入目标（键盘已经被用户自己收起时调用）。 */
    public static void release(View v) {
        if (target.get() == v) {
            target = new WeakReference<>(null);
            InputMethodManager imm = imm(v);
            if (imm != null) {
                imm.restartInput(v);
            }
        }
    }

    /** 屏幕键盘现在是否显示着（Android 11 起才能可靠判断；更早的系统返回 null）。 */
    public static Boolean imeVisible(View v) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsets in = v.getRootWindowInsets();
            if (in != null) {
                return in.isVisible(WindowInsets.Type.ime());
            }
        }
        return null;
    }

    private static InputMethodManager imm(View v) {
        return (InputMethodManager) v.getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
    }

    private static boolean isModifierKey(int keyCode) {
        return KeyEvent.isModifierKey(keyCode);
    }

    /**
     * 只发按键的输入连接：输入法的文字（{@code commitText}）由 BaseInputConnection 换成按键事件
     * （单个字符）或 ACTION_MULTIPLE 事件（多个字符，例如中文），发给画面视图，由上游原有的按键处理发给对面。
     */
    private static final class KeyOnlyConnection extends BaseInputConnection {
        KeyOnlyConnection(View v) {
            super(v, false);
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            boolean r = super.sendKeyEvent(event);
            boolean done = event.getAction() == KeyEvent.ACTION_MULTIPLE
                    || (event.getAction() == KeyEvent.ACTION_UP && !isModifierKey(event.getKeyCode()));
            if (done && observer != null) {
                // 按键事件在界面线程上同步交给上游处理；稍等一下再抬起修饰键，保证顺序在这个键之后
                final KeyObserver o = observer;
                main.postDelayed(o::onImeKeyDone, 30);
            }
            return r;
        }

        @Override
        public boolean performEditorAction(int actionCode) {
            // 有的输入法在 TYPE_NULL 下把回车键报成“编辑器动作”：当作回车键发出去
            tap(KeyEvent.KEYCODE_ENTER);
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int beforeLength, int afterLength) {
            // 有的输入法用“删除光标前后的字”代替退格键：这里没有文字可删，换成退格 / 向后删除键
            for (int i = 0; i < Math.min(beforeLength, 64); i++) {
                tap(KeyEvent.KEYCODE_DEL);
            }
            for (int i = 0; i < Math.min(afterLength, 64); i++) {
                tap(KeyEvent.KEYCODE_FORWARD_DEL);
            }
            return true;
        }

        private void tap(int keyCode) {
            long t = android.os.SystemClock.uptimeMillis();
            int flags = KeyEvent.FLAG_SOFT_KEYBOARD | KeyEvent.FLAG_KEEP_TOUCH_MODE;
            sendKeyEvent(new KeyEvent(t, t, KeyEvent.ACTION_DOWN, keyCode, 0, 0,
                    android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, flags));
            sendKeyEvent(new KeyEvent(t, t, KeyEvent.ACTION_UP, keyCode, 0, 0,
                    android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, flags));
        }
    }
}
