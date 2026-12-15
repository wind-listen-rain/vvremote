package com.vvremote.android.stream;

import android.annotation.SuppressLint;
import android.content.Context;
import android.graphics.Typeface;
import android.text.SpannableStringBuilder;
import android.text.style.ForegroundColorSpan;
import android.text.style.StyleSpan;
import android.view.Gravity;
import android.widget.CheckBox;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

/**
 * 操作说明。内容对照上游代码里实际的手势写（binding/input/touch/AbsoluteTouchContext、RelativeTouchContext
 * 和 Game.handleMotionEvent），时间数字取自那里：长按 650 毫秒、双击间隔 250 毫秒、三指轻点 300 毫秒内。
 */
@SuppressLint("ViewConstructor")
final class GuidePanel extends FrameLayout {
    interface Callbacks {
        void onGuideClosed(boolean dontAutoShow);
    }

    private final LinearLayout body;
    private final CheckBox dontShow;

    GuidePanel(Context c, Callbacks callbacks) {
        super(c);
        setClickable(true);

        LinearLayout card = new LinearLayout(c);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setBackground(Style.panel(c));
        int p = Style.dp(c, 18);
        card.setPadding(p, p, p, Style.dp(c, 12));
        addView(card, new LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT));

        TextView title = Style.text(c, "怎么操作对面的电脑", 20, Style.TEXT);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        card.addView(title);

        ScrollView scroll = new ScrollView(c);
        scroll.setVerticalScrollBarEnabled(true);
        body = new LinearLayout(c);
        body.setOrientation(LinearLayout.VERTICAL);
        scroll.addView(body);
        LinearLayout.LayoutParams slp = new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f);
        slp.topMargin = Style.dp(c, 8);
        card.addView(scroll, slp);

        LinearLayout bottom = new LinearLayout(c);
        bottom.setOrientation(LinearLayout.HORIZONTAL);
        bottom.setGravity(Gravity.CENTER_VERTICAL | Gravity.END);
        dontShow = new CheckBox(c);
        dontShow.setText("以后不再自动弹出（随时可以在菜单里再看）");
        dontShow.setTextColor(Style.TEXT_2);
        dontShow.setTextSize(14);
        dontShow.setButtonTintList(Style.tint(Style.ACCENT));
        dontShow.setChecked(true);
        dontShow.setFocusable(false);
        bottom.addView(dontShow, new LinearLayout.LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f));
        TextView ok = Style.button(c, "知道了", true);
        ok.setOnClickListener(v -> callbacks.onGuideClosed(dontShow.isChecked()));
        bottom.addView(ok, new LinearLayout.LayoutParams(LayoutParams.WRAP_CONTENT, Style.dp(c, 44)));
        LinearLayout.LayoutParams blp = new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        blp.topMargin = Style.dp(c, 10);
        card.addView(bottom, blp);
    }

    boolean dontShowChecked() {
        return dontShow.isChecked();
    }

    /** 重新填内容。{@code trackpad}：现在的触摸方式；{@code auto}：是不是自动弹出的（决定显不显示“不再弹出”）。 */
    void fill(boolean trackpad, boolean auto) {
        body.removeAllViews();
        dontShow.setVisibility(auto ? VISIBLE : GONE);

        section("圆形按钮（最常用）");
        para("画面边上有个半透明的圆形按钮，点它打开菜单：屏幕键盘、辅助键（Esc、Ctrl、F1 等）、打字（中文）、"
                + "切换触摸方式、这份说明、断开连接。按住按钮可以拖到左边或右边任意高度。");

        section("现在的触摸方式：" + (trackpad ? "当触摸板用" : "点哪是哪") + "（在菜单里切换）");
        if (!trackpad) {
            para("手指点到哪，对面的鼠标就到哪。");
            item("点一下", "鼠标左键单击");
            item("快速点两下", "双击");
            item("按住不动一会儿（约半秒多）再松开", "右键单击（弹出右键菜单）");
            item("一根手指按住拖动", "按住左键拖（选中文字、拖动窗口或文件）");
            item("两根手指放上去上下拖", "滚动页面");
        } else {
            para("像笔记本电脑的触摸板：手指滑动带着对面的鼠标指针走，指针不跟着手指的位置。");
            item("一根手指滑动", "移动鼠标指针");
            item("点一下", "左键单击；快速点两下 = 双击");
            item("两根手指同时点一下", "右键单击（不灵时换成“点哪是哪”用长按）");
            item("按住不动一会儿（约半秒多）再滑动", "按住左键拖动");
            item("两根手指上下滑", "滚动页面");
        }

        section("打字");
        item("屏幕键盘", "圆形按钮 →“屏幕键盘”。再点一次收起。");
        item("辅助键", "键盘上方那一排：Esc、Tab、Ctrl、Alt、Win、方向键、F1–F12 等，可以左右滑。"
                + "Ctrl 这类键点一下会亮起，再按下一个键时一起生效，按完自动松开；连点两下会一直按着（带锁），再点一下松开。"
                + "“组合键”里有复制、粘贴、全选、撤销、切换窗口、显示桌面、切换输入法等。不开屏幕键盘也能从菜单单独打开这一排。");
        item("打中文、粘贴一大段", "圆形按钮 →“打字（中文）”：在输入框里用平板自己的输入法打好，点“发送”。"
                + "文字会直接出现在对面电脑的光标处，不经过对面的输入法。表情符号暂时发不过去。");
        item("三根手指同时点一下", "也能呼出或收起屏幕键盘。有的平板系统自己占用了三指手势（例如三指截屏），不灵就用圆形按钮。");
        para("接上实体键盘、鼠标也可以直接用。");

        section("结束");
        item("断开连接", "圆形按钮 →“断开连接”。");
        item("平板的“返回”", "只是关掉画面、回到连接页面，连接还在，那里可以重新打开画面或断开。");
    }

    private void section(String s) {
        TextView t = Style.text(getContext(), s, 16, Style.ACCENT);
        t.setTypeface(Typeface.DEFAULT_BOLD);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        lp.topMargin = Style.dp(getContext(), 12);
        lp.bottomMargin = Style.dp(getContext(), 2);
        body.addView(t, lp);
    }

    private void para(String s) {
        TextView t = Style.text(getContext(), s, 15, Style.TEXT);
        t.setLineSpacing(0, 1.15f);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        lp.topMargin = Style.dp(getContext(), 4);
        body.addView(t, lp);
    }

    private void item(String what, String does) {
        SpannableStringBuilder b = new SpannableStringBuilder();
        b.append("• ");
        int s = b.length();
        b.append(what);
        b.setSpan(new StyleSpan(Typeface.BOLD), s, b.length(), 0);
        b.append(" = ");
        int s2 = b.length();
        b.append(does);
        b.setSpan(new ForegroundColorSpan(0xFFD9DEE7), s2, b.length(), 0);
        TextView t = Style.text(getContext(), b, 15, Style.TEXT);
        t.setLineSpacing(0, 1.15f);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        lp.topMargin = Style.dp(getContext(), 4);
        body.addView(t, lp);
    }
}
