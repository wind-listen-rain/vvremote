package com.vvremote.android.stream;

import android.annotation.SuppressLint;
import android.content.Context;
import android.text.InputFilter;
import android.text.InputType;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.inputmethod.EditorInfo;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.TextView;

import com.vvremote.android.link.input.TextPlan;

/**
 * 文字输入条：普通的输入框，用平板自己的输入法（中文、粘贴都行），点“发送”把整段文字发给对面电脑。
 * 发送后清空、留着输入条，可以接着打。
 */
@SuppressLint("ViewConstructor")
final class TextBar extends LinearLayout {
    interface Callbacks {
        /** 要发送这段文字。返回给用户看的结果说明。 */
        String onSendText(String text, boolean enterAfter);

        void onTextBarClose();
    }

    private static final String NOTE = "文字会直接出现在对面电脑的光标处，不经过对面的输入法。表情符号暂时发不过去。";

    final EditText input;
    private final CheckBox enter;
    private final TextView note;
    private final Callbacks callbacks;

    TextBar(Context c, Callbacks callbacks) {
        super(c);
        this.callbacks = callbacks;
        setOrientation(VERTICAL);
        setBackground(Style.panel(c));
        int pad = Style.dp(c, 8);
        setPadding(pad + Style.dp(c, 4), pad, pad, pad);
        setClickable(true); // 空白处的触摸不漏给画面

        note = Style.text(c, NOTE, 13, Style.TEXT_2);
        LayoutParams nlp = new LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        nlp.bottomMargin = Style.dp(c, 6);
        addView(note, nlp);

        LinearLayout row = new LinearLayout(c);
        row.setOrientation(HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        addView(row, new LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT));

        input = new NoLeakEditText(c);
        input.setHint("在这里打字或粘贴（可以打中文），点“发送”传到对面电脑");
        input.setHintTextColor(0x88FFFFFF);
        input.setTextColor(Style.TEXT);
        input.setTextSize(16);
        input.setMinHeight(Style.dp(c, 44));
        input.setMaxLines(4);
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE);
        input.setImeOptions(EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_EXTRACT_UI);
        input.setFilters(new InputFilter[]{new InputFilter.LengthFilter(TextPlan.MAX_INPUT_CHARS)});
        input.setBackground(Style.round(c, 0x33FFFFFF, 8));
        input.setPadding(Style.dp(c, 10), Style.dp(c, 6), Style.dp(c, 10), Style.dp(c, 6));
        row.addView(input, new LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f));

        enter = new CheckBox(c);
        enter.setText("发送后按回车");
        enter.setTextColor(Style.TEXT);
        enter.setTextSize(14);
        enter.setButtonTintList(Style.tint(Style.ACCENT));
        enter.setFocusable(false);
        LayoutParams elp = new LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT);
        elp.leftMargin = Style.dp(c, 6);
        row.addView(enter, elp);

        TextView send = Style.button(c, "发送", true);
        send.setOnClickListener(v -> send());
        LayoutParams slp = new LayoutParams(LayoutParams.WRAP_CONTENT, Style.dp(c, 44));
        slp.leftMargin = Style.dp(c, 6);
        row.addView(send, slp);

        TextView close = Style.button(c, "×", false);
        close.setTextSize(20);
        close.setContentDescription("关闭文字输入");
        close.setPadding(0, 0, 0, 0);
        close.setOnClickListener(v -> callbacks.onTextBarClose());
        LayoutParams clp = new LayoutParams(Style.dp(c, 44), Style.dp(c, 44));
        clp.leftMargin = Style.dp(c, 6);
        row.addView(close, clp);
    }

    private void send() {
        String text = input.getText().toString();
        if (text.isEmpty()) {
            showNote("先在框里打几个字。");
            return;
        }
        String result = callbacks.onSendText(text, enter.isChecked());
        input.setText("");
        showNote(result);
    }

    private final Runnable restoreNote = this::restoreNote;

    private void restoreNote() {
        note.setText(NOTE);
        note.setTextColor(Style.TEXT_2);
    }

    private void showNote(String s) {
        note.setText(s);
        note.setTextColor(Style.ACCENT);
        removeCallbacks(restoreNote);
        postDelayed(restoreNote, 3000);
    }

    /**
     * 输入框：自己处理不了的按键（例如框里没字时按退格、到头了再按方向键）不往上交给串流界面，
     * 免得被上游当成按键发到对面电脑。返回键收起输入条。
     */
    private final class NoLeakEditText extends EditText {
        NoLeakEditText(Context c) {
            super(c);
        }

        @Override
        public boolean onKeyDown(int keyCode, KeyEvent event) {
            boolean r = super.onKeyDown(keyCode, event);
            return r || !event.isSystem() || keyCode == KeyEvent.KEYCODE_BACK;
        }

        @Override
        public boolean onKeyUp(int keyCode, KeyEvent event) {
            if (keyCode == KeyEvent.KEYCODE_BACK) {
                callbacks.onTextBarClose();
                return true;
            }
            boolean r = super.onKeyUp(keyCode, event);
            return r || !event.isSystem();
        }

        @Override
        public boolean onKeyMultiple(int keyCode, int repeatCount, KeyEvent event) {
            super.onKeyMultiple(keyCode, repeatCount, event);
            return true;
        }
    }
}
