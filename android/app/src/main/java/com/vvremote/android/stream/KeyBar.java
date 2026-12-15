package com.vvremote.android.stream;

import android.annotation.SuppressLint;
import android.content.Context;
import android.graphics.Typeface;
import android.os.SystemClock;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.widget.HorizontalScrollView;
import android.widget.LinearLayout;
import android.widget.TextView;

import com.vvremote.android.link.input.Combo;
import com.vvremote.android.link.input.Keys;
import com.vvremote.android.link.input.Modifier;
import com.vvremote.android.link.input.ModifierLatch;

import java.util.EnumMap;
import java.util.Map;

/**
 * 屏幕键盘上方的一排辅助键（可横向滑动）：“按键”页是 Esc、Tab、Ctrl、Alt、Win、Shift、方向键、Del、Home、End、
 * PgUp、PgDn、F1–F12 等；“组合键”页是复制、粘贴、切换窗口等。左边的按钮在两页之间切换，右边的 × 收起这一排。
 *
 * <p>普通键：轻点 = 按一下；按住约 0.35 秒以上 = 一直按着（对面会自己连发，松手抬起）。
 * 按下要等确认是“点”还是“按住”才发，所以手指在这一排上左右滑动翻页时不会误按。
 */
@SuppressLint("ViewConstructor")
final class KeyBar extends LinearLayout implements ModifierLatch.Listener {
    interface Callbacks {
        void onKeyBarClose();
    }

    private static final long HOLD_MS = 350;

    private final ModifierLatch latch;
    private final Callbacks callbacks;
    private final LinearLayout keysRow;
    private final LinearLayout combosRow;
    private final HorizontalScrollView scroll;
    private final TextView pageToggle;
    private final Map<Modifier, TextView> modButtons = new EnumMap<>(Modifier.class);
    private boolean showingCombos;

    KeyBar(Context c, ModifierLatch latch, Callbacks callbacks) {
        super(c);
        this.latch = latch;
        this.callbacks = callbacks;
        setOrientation(HORIZONTAL);
        setGravity(Gravity.CENTER_VERTICAL);
        setBackground(Style.panel(c));
        int pad = Style.dp(c, 4);
        setPadding(pad, pad, pad, pad);
        setClickable(true); // 空白处的触摸也不漏给画面

        pageToggle = Style.button(c, "组合键", false);
        pageToggle.setTextSize(14);
        pageToggle.setTextColor(Style.ACCENT);
        pageToggle.setPadding(Style.dp(c, 10), 0, Style.dp(c, 10), 0);
        pageToggle.setOnClickListener(v -> showPage(!showingCombos));
        addView(pageToggle, new LayoutParams(LayoutParams.WRAP_CONTENT, Style.dp(c, 44)));

        scroll = new HorizontalScrollView(c);
        scroll.setHorizontalScrollBarEnabled(false);
        scroll.setFillViewport(false);
        LinearLayout holder = new LinearLayout(c);
        holder.setOrientation(HORIZONTAL);
        keysRow = row(c);
        combosRow = row(c);
        holder.addView(keysRow);
        holder.addView(combosRow);
        scroll.addView(holder);
        LayoutParams slp = new LayoutParams(0, Style.dp(c, 48), 1f);
        slp.leftMargin = Style.dp(c, 4);
        slp.rightMargin = Style.dp(c, 4);
        addView(scroll, slp);

        TextView close = Style.button(c, "×", false);
        close.setTextSize(20);
        close.setContentDescription("收起辅助键");
        close.setMinWidth(Style.dp(c, 44));
        close.setPadding(0, 0, 0, 0);
        close.setOnClickListener(v -> callbacks.onKeyBarClose());
        addView(close, new LayoutParams(Style.dp(c, 44), Style.dp(c, 44)));

        key(keysRow, "Esc", Keys.VK_ESCAPE);
        key(keysRow, "Tab", Keys.VK_TAB);
        for (Modifier m : new Modifier[]{Modifier.CTRL, Modifier.ALT, Modifier.WIN, Modifier.SHIFT}) {
            modifier(keysRow, m);
        }
        gap(keysRow);
        key(keysRow, "↑", Keys.VK_UP);
        key(keysRow, "↓", Keys.VK_DOWN);
        key(keysRow, "←", Keys.VK_LEFT);
        key(keysRow, "→", Keys.VK_RIGHT);
        gap(keysRow);
        key(keysRow, "回车", Keys.VK_RETURN);
        key(keysRow, "退格", Keys.VK_BACK);
        key(keysRow, "Del", Keys.VK_DELETE);
        key(keysRow, "Home", Keys.VK_HOME);
        key(keysRow, "End", Keys.VK_END);
        key(keysRow, "PgUp", Keys.VK_PRIOR);
        key(keysRow, "PgDn", Keys.VK_NEXT);
        gap(keysRow);
        for (int i = 1; i <= 12; i++) {
            key(keysRow, "F" + i, Keys.f(i));
        }
        for (Combo combo : Combo.DEFAULTS) {
            combo(combosRow, combo);
        }
        showPage(false);
    }

    private static LinearLayout row(Context c) {
        LinearLayout r = new LinearLayout(c);
        r.setOrientation(HORIZONTAL);
        r.setGravity(Gravity.CENTER_VERTICAL);
        return r;
    }

    private void showPage(boolean combos) {
        showingCombos = combos;
        keysRow.setVisibility(combos ? GONE : VISIBLE);
        combosRow.setVisibility(combos ? VISIBLE : GONE);
        pageToggle.setText(combos ? "单个键" : "组合键");
        scroll.scrollTo(0, 0);
    }

    private TextView cell(LinearLayout row, CharSequence label) {
        Context c = getContext();
        TextView t = Style.text(c, label, 15, Style.TEXT);
        t.setGravity(Gravity.CENTER);
        t.setMinWidth(Style.dp(c, 50));
        t.setPadding(Style.dp(c, 10), 0, Style.dp(c, 10), 0);
        t.setBackground(Style.pressable(c, Style.KEY, Style.KEY_PRESSED, 8));
        t.setFocusable(false);
        LayoutParams lp = new LayoutParams(LayoutParams.WRAP_CONTENT, Style.dp(c, 44));
        lp.rightMargin = Style.dp(c, 5);
        row.addView(t, lp);
        return t;
    }

    private void gap(LinearLayout row) {
        View v = new View(getContext());
        row.addView(v, new LayoutParams(Style.dp(getContext(), 8), 1));
    }

    @SuppressLint("ClickableViewAccessibility")
    private void key(LinearLayout row, String label, final int vk) {
        final TextView t = cell(row, label);
        t.setContentDescription(label + " 键");
        t.setOnTouchListener(new OnTouchListener() {
            boolean held;
            final Runnable hold = () -> {
                held = true;
                t.getParent().requestDisallowInterceptTouchEvent(true); // 按住时不让这一排翻页
                latch.keyDown(vk);
            };

            @Override
            public boolean onTouch(View v, MotionEvent e) {
                switch (e.getActionMasked()) {
                    case MotionEvent.ACTION_DOWN:
                        held = false;
                        t.setPressed(true);
                        t.postDelayed(hold, HOLD_MS);
                        return true;
                    case MotionEvent.ACTION_UP:
                        t.removeCallbacks(hold);
                        t.setPressed(false);
                        if (held) {
                            latch.keyUp(vk);
                        } else if (e.getX() >= 0 && e.getX() <= t.getWidth() && e.getY() >= 0 && e.getY() <= t.getHeight()) {
                            latch.tapKey(vk);
                        }
                        return true;
                    case MotionEvent.ACTION_CANCEL:
                        t.removeCallbacks(hold);
                        t.setPressed(false);
                        if (held) {
                            latch.keyUp(vk);
                        }
                        return true;
                    default:
                        return true;
                }
            }
        });
    }

    private void modifier(LinearLayout row, final Modifier m) {
        TextView t = cell(row, m.label);
        t.setClickable(true);
        t.setOnClickListener(v -> latch.tap(m, SystemClock.uptimeMillis()));
        modButtons.put(m, t);
    }

    private void combo(LinearLayout row, final Combo combo) {
        Context c = getContext();
        TextView t = cell(row, combo.label + "\n" + combo.keys);
        t.setTextSize(13);
        t.setLineSpacing(0, 0.95f);
        t.setClickable(true);
        t.setContentDescription(combo.label + "，" + combo.keys);
        t.setOnClickListener(v -> latch.combo(combo));
        // 第二行（实际按的键）用小一点的灰字
        android.text.SpannableString s = new android.text.SpannableString(combo.label + "\n" + combo.keys);
        int start = combo.label.length() + 1;
        s.setSpan(new android.text.style.ForegroundColorSpan(Style.TEXT_2), start, s.length(), 0);
        s.setSpan(new android.text.style.RelativeSizeSpan(0.8f), start, s.length(), 0);
        t.setText(s);
        t.setPadding(Style.dp(c, 10), 0, Style.dp(c, 10), 0);
    }

    @Override
    public void onModifiersChanged() {
        Context c = getContext();
        for (Map.Entry<Modifier, TextView> e : modButtons.entrySet()) {
            TextView t = e.getValue();
            ModifierLatch.State s = latch.state(e.getKey());
            switch (s) {
                case ONCE:
                    t.setText(e.getKey().label);
                    t.setTextColor(Style.ACCENT_TEXT);
                    t.setTypeface(Typeface.DEFAULT_BOLD);
                    t.setBackground(Style.pressable(c, Style.ACCENT, 0xFF9CC2FF, 8));
                    t.setContentDescription(e.getKey().label + "，已锁住一次");
                    break;
                case LOCKED:
                    t.setText(e.getKey().label + " 🔒");
                    t.setTextColor(Style.ACCENT_TEXT);
                    t.setTypeface(Typeface.DEFAULT_BOLD);
                    t.setBackground(Style.pressable(c, 0xFFFFD36F, 0xFFFFE3A0, 8));
                    t.setContentDescription(e.getKey().label + "，一直按住");
                    break;
                default:
                    t.setText(e.getKey().label);
                    t.setTextColor(Style.TEXT);
                    t.setTypeface(Typeface.DEFAULT);
                    t.setBackground(Style.pressable(c, Style.KEY, Style.KEY_PRESSED, 8));
                    t.setContentDescription(e.getKey().label + " 键");
                    break;
            }
        }
    }
}
