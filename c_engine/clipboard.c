/* X11 clipboard selection bridge, session-scoped. Text remains unchanged for
 * non-image peers; Windows desktop peers may negotiate PNG. INCR is bounded
 * in both directions so screenshots need not fit a single X11 request. */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/extensions/Xfixes.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <time.h>

#define TEXT_LIMIT (64 * 1024)
#define IMAGE_LIMIT (50 * 1024 * 1024)
#define CHUNK (64 * 1024)
#define TRANSFER_TIMEOUT_MS 15000
#define OUT_SLOTS 4
#define KIND_TEXT 1
#define KIND_PNG 2

typedef struct {
    Window window;
    Atom property, target;
    size_t offset;
    uint64_t deadline;
} Outgoing;
typedef struct {
    Display *display;
    Window window;
    Atom selection, utf8, targets, text, property, png, xpng, incr;
    int fixes_event, images, requested_targets, owns_selection, owned_kind;
    Time request_time;
    Atom requested_target;
    unsigned char *owned;
    size_t owned_length;
    unsigned char *received;
    size_t received_length, received_capacity;
    int receiving, received_kind;
    uint64_t receive_deadline;
    Outgoing sending[OUT_SLOTS];
} NativeClipboard;

static uint64_t now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC,&t);
    return (uint64_t)t.tv_sec*1000+(uint64_t)t.tv_nsec/1000000;
}
static void clear_receive(NativeClipboard *c) {
    free(c->received);c->received=NULL;c->received_length=0;c->received_capacity=0;c->receiving=0;
}
static void clear_send(NativeClipboard *c) { memset(c->sending,0,sizeof(c->sending)); }

void *clipboard_open_mode(const char *display_name,int images) {
    NativeClipboard *c = calloc(1, sizeof(*c));
    if (!c) return NULL;
    c->display = XOpenDisplay(display_name);
    if (!c->display) { free(c); return NULL; }
    int error;
    if (!XFixesQueryExtension(c->display, &c->fixes_event, &error)) {
        XCloseDisplay(c->display); free(c); return NULL;
    }
    c->window = XCreateSimpleWindow(c->display, DefaultRootWindow(c->display),0,0,1,1,0,0,0);
    c->selection = XInternAtom(c->display, "CLIPBOARD", False);
    c->utf8 = XInternAtom(c->display, "UTF8_STRING", False);
    c->targets = XInternAtom(c->display, "TARGETS", False);
    c->text = XInternAtom(c->display, "TEXT", False);
    c->property = XInternAtom(c->display, "UU_NATIVE_CLIPBOARD", False);
    c->png=XInternAtom(c->display,"image/png",False);
    c->xpng=XInternAtom(c->display,"image/x-png",False);
    c->incr=XInternAtom(c->display,"INCR",False);
    c->images=images!=0;
    XSelectInput(c->display,c->window,PropertyChangeMask);
    XFixesSelectSelectionInput(c->display,c->window,c->selection,
        XFixesSetSelectionOwnerNotifyMask|XFixesSelectionWindowDestroyNotifyMask|XFixesSelectionClientCloseNotifyMask);
    XSync(c->display,False); // server has installed the XFixes listener before readiness
    return c;
}
void *clipboard_open(const char *display_name) { return clipboard_open_mode(display_name,0); }

static int set_owned(NativeClipboard *c,const unsigned char *data,size_t length,int kind) {
    if (length>(kind==KIND_PNG?IMAGE_LIMIT:TEXT_LIMIT)|| (kind==KIND_PNG&&(!c->images||length==0)))return -1;
    unsigned char *copy=malloc(length+1);
    if (!copy)return -1;
    memcpy(copy,data,length);copy[length]=0;
    XSetSelectionOwner(c->display,c->selection,c->window,CurrentTime);
    if (XGetSelectionOwner(c->display,c->selection)!=c->window){free(copy);return -1;}
    clear_receive(c);clear_send(c);
    free(c->owned);c->owned=copy;c->owned_length=length;c->owned_kind=kind;c->owns_selection=1;
    XFlush(c->display);return 0;
}
int clipboard_set(void *handle,const unsigned char *text,size_t length){return set_owned(handle,text,length,KIND_TEXT);}
int clipboard_set_image(void *handle,const unsigned char *data,size_t length){return set_owned(handle,data,length,KIND_PNG);}

static void answer_request(NativeClipboard *c,XSelectionRequestEvent *r) {
    XEvent reply;memset(&reply,0,sizeof(reply));
    reply.xselection=(XSelectionEvent){.type=SelectionNotify,.display=r->display,.requestor=r->requestor,
        .selection=r->selection,.target=r->target,.time=r->time,.property=None};
    Atom property=r->property==None?r->target:r->property;
    if (r->selection==c->selection&&c->owns_selection) {
        if (r->target==c->targets){
            Atom targets[]={c->targets,c->owned_kind==KIND_PNG?c->png:c->utf8,c->owned_kind==KIND_PNG?c->xpng:c->text};
            XChangeProperty(c->display,r->requestor,property,XA_ATOM,32,PropModeReplace,(unsigned char*)targets,3);
            reply.xselection.property=property;
        }else if ((c->owned_kind==KIND_TEXT&&(r->target==c->utf8||r->target==c->text))
              ||(c->owned_kind==KIND_PNG&&(r->target==c->png||r->target==c->xpng))){
            Atom target=c->owned_kind==KIND_PNG?r->target:c->utf8;
            if(c->owned_length<=CHUNK){
                XChangeProperty(c->display,r->requestor,property,target,8,PropModeReplace,c->owned,(int)c->owned_length);
                reply.xselection.property=property;
            }else{
                uint64_t now=now_ms();
                for(int i=0;i<OUT_SLOTS;i++){
                    Outgoing *o=&c->sending[i];
                    if(o->window&&o->deadline>=now)continue;
                    XWindowAttributes attr;
                    if(!XGetWindowAttributes(c->display,r->requestor,&attr))break;
                    XSelectInput(c->display,r->requestor,attr.your_event_mask|PropertyChangeMask|StructureNotifyMask);
                    unsigned long length=c->owned_length;
                    XChangeProperty(c->display,r->requestor,property,c->incr,32,PropModeReplace,(unsigned char*)&length,1);
                    *o=(Outgoing){r->requestor,property,target,0,now+TRANSFER_TIMEOUT_MS};
                    reply.xselection.property=property;break;
                }
            }
        }
    }
    XSendEvent(c->display,r->requestor,False,0,&reply);XFlush(c->display);
}
static void send_chunk(NativeClipboard *c,XPropertyEvent *p){
    if(p->state!=PropertyDelete||!c->owns_selection)return;
    for(int i=0;i<OUT_SLOTS;i++){
        Outgoing *o=&c->sending[i];
        if(o->window!=p->window||o->property!=p->atom)continue;
        if(now_ms()>o->deadline){o->window=None;continue;}
        size_t left=c->owned_length-o->offset;
        size_t n=left>CHUNK?CHUNK:left;
        XChangeProperty(c->display,o->window,o->property,o->target,8,PropModeReplace,c->owned+o->offset,(int)n);
        o->offset+=n;o->deadline=now_ms()+TRANSFER_TIMEOUT_MS;
        if(!n)o->window=None;
        XFlush(c->display);
    }
}
static void request_target(NativeClipboard *c,Atom target){
    c->requested_target=target;
    XDeleteProperty(c->display,c->window,c->property);
    XConvertSelection(c->display,c->selection,target,c->property,c->window,c->request_time);
    XFlush(c->display);
}
static int data_kind(NativeClipboard *c,Atom actual){
    if(actual==c->utf8)return KIND_TEXT;
    if(c->images&&(actual==c->png||actual==c->xpng))return KIND_PNG;
    return 0;
}
static size_t limit_for(int kind,size_t cap){size_t n=kind==KIND_PNG?IMAGE_LIMIT:TEXT_LIMIT;return n<cap?n:cap;}

static int receive_chunk(NativeClipboard *c,unsigned char *out,size_t capacity,int *kind){
    Atom actual;int format;unsigned long length,remaining;
    unsigned char *data=NULL;
    int status=XGetWindowProperty(c->display,c->window,c->property,0,(IMAGE_LIMIT+3)/4,True,AnyPropertyType,&actual,&format,&length,&remaining,&data);
    int result=-2;
    if(status!=Success||format!=8||remaining||data_kind(c,actual)!=c->received_kind||c->received_length>limit_for(c->received_kind,capacity)||length>limit_for(c->received_kind,capacity)-c->received_length){
        clear_receive(c);result=-1;XDeleteProperty(c->display,c->window,c->property);
    }else if(!length){
        *kind=c->received_kind;
        if(c->received_length)memcpy(out,c->received,c->received_length);
        result=(int)c->received_length;clear_receive(c);
    }else{
        size_t need=c->received_length+length;
        if(need>c->received_capacity){
            size_t next=c->received_capacity?c->received_capacity*2:CHUNK;
            if(next<need)next=need;
            size_t max=limit_for(c->received_kind,capacity);if(next>max)next=max;
            unsigned char *p=realloc(c->received,next);
            if(!p){clear_receive(c);result=-1;goto done;}
            c->received=p;c->received_capacity=next;
        }
        memcpy(c->received+c->received_length,data,length);c->received_length=need;
        c->receive_deadline=now_ms()+TRANSFER_TIMEOUT_MS;
    }
done:
    if(data)XFree(data);
    XFlush(c->display);return result;
}

/* -2 no update, -1 invalid/oversized, >=0 byte length; kind=TEXT or PNG. */
int clipboard_poll_kind(void *handle,unsigned char *out,size_t capacity,int *kind){
    NativeClipboard *c=handle;
    if(c->receiving&&now_ms()>c->receive_deadline){clear_receive(c);XDeleteProperty(c->display,c->window,c->property);}
    for(int count=0;count<64&&XPending(c->display);count++){
        XEvent event;XNextEvent(c->display,&event);
        if(event.type==SelectionRequest)answer_request(c,&event.xselectionrequest);
        else if(event.type==SelectionClear){c->owns_selection=0;clear_send(c);}
        else if(event.type==DestroyNotify){
            for(int i=0;i<OUT_SLOTS;i++)if(c->sending[i].window==event.xdestroywindow.window)c->sending[i].window=None;
        }else if(event.type==PropertyNotify){
            XPropertyEvent *p=&event.xproperty;
            if(c->receiving&&p->window==c->window&&p->atom==c->property&&p->state==PropertyNewValue){
                int result=receive_chunk(c,out,capacity,kind);if(result!=-2)return result;
            }else send_chunk(c,p);
        }else if(event.type==c->fixes_event+XFixesSelectionNotify){
            XFixesSelectionNotifyEvent *change=(void*)&event;
            if(change->selection!=c->selection||change->owner==c->window||change->owner==None)continue;
            clear_receive(c);
            c->request_time=change->selection_timestamp;
            c->requested_targets=c->images;
            request_target(c,c->images?c->targets:c->utf8);
        }else if(event.type==SelectionNotify){
            XSelectionEvent *n=&event.xselection;
            if(n->selection!=c->selection||n->time!=c->request_time||n->target!=c->requested_target||c->owns_selection)continue;
            if(n->property==None){
                if(c->requested_targets){c->requested_targets=0;request_target(c,c->utf8);continue;}
                return -1;
            }
            Atom actual;int format;unsigned long length,remaining;unsigned char *data=NULL;
            int status=XGetWindowProperty(c->display,c->window,c->property,0,(IMAGE_LIMIT+3)/4,True,AnyPropertyType,&actual,&format,&length,&remaining,&data);
            if(c->requested_targets){
                Atom target=c->utf8;
                if(status==Success&&actual==XA_ATOM&&format==32&&!remaining&&length<=4096){
                    Atom *atoms=(Atom*)data;
                    for(unsigned long i=0;i<length;i++){if(atoms[i]==c->png){target=c->png;break;}if(atoms[i]==c->xpng)target=c->xpng;}
                }
                if(data)XFree(data);
                c->requested_targets=0;request_target(c,target);continue;
            }
            int result=-1;
            if(status==Success&&actual==c->incr&&format==32&&length==1&&!remaining&&data){
                int k=data_kind(c,c->requested_target);
                unsigned long announced=*(unsigned long*)data;
                if(k&&announced<=limit_for(k,capacity)){
                    clear_receive(c);c->receiving=1;c->received_kind=k;c->receive_deadline=now_ms()+TRANSFER_TIMEOUT_MS;
                    result=-2;
                }
            }else{
                int k=data_kind(c,actual);
                if(status==Success&&k&&format==8&&!remaining&&length<=limit_for(k,capacity)){
                    if(length)memcpy(out,data,length);
                    *kind=k;result=(int)length;
                }
            }
            if(data)XFree(data);
            // XGetWindowProperty(delete=True) has already deleted a complete
            // INCR announcement. A second delete could remove its first chunk.
            if(status!=Success||remaining)XDeleteProperty(c->display,c->window,c->property);
            XFlush(c->display);
            if(result!=-2)return result;
        }
    }
    return -2;
}
int clipboard_poll(void *handle,unsigned char *out,size_t capacity){
    int kind=0;int result=clipboard_poll_kind(handle,out,capacity,&kind);
    return result>=0&&kind!=KIND_TEXT?-1:result;
}
void clipboard_close(void *handle){
    NativeClipboard *c=handle;
    clear_receive(c);free(c->owned);XDestroyWindow(c->display,c->window);XCloseDisplay(c->display);free(c);
}
