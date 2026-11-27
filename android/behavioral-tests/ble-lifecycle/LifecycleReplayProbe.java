import androidx.lifecycle.*;
import java.util.*;

/** Runs the cached, unmodified AndroidX LifecycleRegistry, not a model of it. */
public final class LifecycleReplayProbe implements LifecycleOwner {
    private final LifecycleRegistry lifecycle = LifecycleRegistry.createUnsafe(this);
    @Override public Lifecycle getLifecycle() { return lifecycle; }
    private List<String> observe() {
        List<String> events = new ArrayList<>();
        lifecycle.addObserver(new DefaultLifecycleObserver() {
            @Override public void onCreate(LifecycleOwner owner) { events.add("create"); }
            @Override public void onStart(LifecycleOwner owner) { events.add("start"); }
            @Override public void onStop(LifecycleOwner owner) { events.add("stop"); }
        });
        return events;
    }
    public static void main(String[] args) {
        LifecycleReplayProbe cold = new LifecycleReplayProbe();
        cold.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_CREATE);
        List<String> coldEvents = cold.observe();
        if (!coldEvents.equals(List.of("create"))) throw new AssertionError(coldEvents);
        System.out.println("cold CREATED registration: " + coldEvents);

        LifecycleReplayProbe stopped = new LifecycleReplayProbe();
        stopped.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_CREATE);
        stopped.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_START);
        stopped.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_STOP);
        List<String> stoppedEvents = stopped.observe();
        if (!stoppedEvents.equals(List.of("create"))) throw new AssertionError(stoppedEvents);
        System.out.println("previously STARTED then STOPPED registration: " + stoppedEvents);

        LifecycleReplayProbe visible = new LifecycleReplayProbe();
        visible.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_CREATE);
        visible.lifecycle.handleLifecycleEvent(Lifecycle.Event.ON_START);
        List<String> visibleEvents = visible.observe();
        if (!visibleEvents.equals(List.of("create", "start"))) throw new AssertionError(visibleEvents);
        System.out.println("STARTED registration: " + visibleEvents);
        System.out.println("PASS: onStop is NOT replayed at CREATED; onStart IS replayed at STARTED");
    }
}
